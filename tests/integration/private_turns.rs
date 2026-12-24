//! A user message with the private marker (`#nomem`) makes its turn private: nothing of it is
//! recalled, sent or queued, however the runs of the capture worker split the transcript.

use super::*;

/// One installation of the plugin in a temporary home.
pub(super) struct Plugin {
    pub(super) temp: TempDir,
    pub(super) paths: TestConfigPaths,
}

impl Plugin {
    pub(super) fn new(url: &str) -> Self {
        let temp = TempDir::new().unwrap();
        let paths = setup_test_ovcli(temp.path(), url, "key");
        Self { temp, paths }
    }

    pub(super) fn envs(&self, extra: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut envs = worker_envs(self.temp.path(), &self.paths);
        envs.extend(
            extra
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
        );
        envs
    }

    /// Writes the transcript of conversation `id` and returns its path.
    pub(super) fn transcript(&self, id: &str, records: &[Value]) -> PathBuf {
        let path = self.temp.path().join(id).join("transcript.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_transcript(&path, records);
        path
    }

    /// Runs hook `event` for conversation `id` with `more` on top of the usual fields.
    pub(super) fn hook(
        &self,
        event: &str,
        id: &str,
        more: &Value,
        envs: &[(&str, &str)],
    ) -> String {
        let mut input = json!({"conversationId": id, "cwd": self.temp.path(),
            "transcriptPath": self.temp.path().join(id).join("transcript.jsonl")});
        for (key, value) in more.as_object().unwrap() {
            input[key] = value.clone();
        }
        let envs = self.envs(envs);
        let refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let out = run_hook_cmd(&["hook", event], &input.to_string(), &refs);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        out.stdout.trim().to_string()
    }

    /// The first model call after the user sent `text`, with `steps` steps in the transcript.
    fn ask(&self, id: &str, text: &str, steps: u64) -> String {
        let input = json!({"lastUserInput": text, "initialNumSteps": steps, "invocationNum": 0});
        self.hook("pre-invocation", id, &input, &[])
    }

    pub(super) fn worker(&self, id: &str, more: &[&str], envs: &[(&str, &str)]) {
        let transcript = self.temp.path().join(id).join("transcript.jsonl");
        let transcript = transcript.display().to_string();
        let cwd = self.temp.path().display().to_string();
        let mut args = vec![
            "worker",
            "--conversation-id",
            id,
            "--transcript-path",
            &transcript,
            "--cwd",
            &cwd,
        ];
        args.extend(more);
        let out = run_with(&args, &self.envs(envs));
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
    }

    pub(super) fn state(&self, id: &str) -> Value {
        let path = self.paths.plugin_data.join("state");
        fs::read(path.join(format!("{id}.json")))
            .map_or(Value::Null, |bytes| serde_json::from_slice(&bytes).unwrap())
    }
}

/// A server address that counts connections and answers none of them.
fn counting_server() -> (String, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let seen = connections.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            seen.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (url, connections)
}

pub(super) fn user(step: u64, text: &str) -> Value {
    json!({"step_index":step,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE",
        "content":format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>")})
}

/// A user message that agy cut short in the transcript.
fn shortened(step: u64, text: &str) -> Value {
    let mut record = user(step, text);
    record["truncated_fields"] = json!(["content"]);
    record
}

pub(super) fn answer(step: u64, text: &str) -> Value {
    json!({"step_index":step,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":text})
}

pub(super) fn system(step: u64, text: &str) -> Value {
    json!({"step_index":step,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":text})
}

pub(super) fn call(step: u64, command: &str) -> Value {
    json!({"step_index":step,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
        {"name":"run_command","args":{"CommandLine":command}}
    ]})
}

pub(super) fn output(step: u64, text: &str) -> Value {
    json!({"step_index":step,"type":"GENERIC","status":"DONE","content":text})
}

/// What the server accepted for conversation `id`, one string per message.
fn sent(mock: &MockServerState, id: &str) -> Vec<String> {
    let session = format!("agy-{id}");
    let captured = mock.captured_messages.lock().unwrap();
    captured
        .iter()
        .filter(|message| message.session_id == session)
        .map(|message| message.body["parts"].to_string())
        .collect()
}

/// Asserts that conversation `id` sent exactly one message for each entry of `expected`, in
/// this order, and none with `PRIVATE` in it.
pub(super) fn assert_sent(mock: &MockServerState, id: &str, expected: &[&str]) {
    let sent = sent(mock, id);
    let matches = sent.len() == expected.len()
        && sent
            .iter()
            .zip(expected)
            .all(|(message, text)| message.contains(text) && !message.contains("PRIVATE"));
    assert!(matches, "{id}: expected {expected:?}, sent {sent:#?}");
}

const NOTE: &str = "source=\\\"private-turn\\\"";

/// The marker decides before `autoRecall` does: the turn is recorded as private and the model
/// told, without any connection to the server and without touching the last recall's snapshot.
#[test]
fn a_private_message_makes_no_request() {
    let (url, connections) = counting_server();
    let plugin = Plugin::new(&url);
    let snapshot = plugin.paths.plugin_data.join("last-recall.json");
    fs::write(&snapshot, "untouched").unwrap();
    for (id, auto_recall) in [("recall-on", "1"), ("recall-off", "0")] {
        plugin.transcript(id, &[user(0, "where is the spare key? #nomem")]);
        let input = json!({"lastUserInput": "where is the spare key? #nomem",
            "initialNumSteps": 1, "invocationNum": 0});
        let out = plugin.hook(
            "pre-invocation",
            id,
            &input,
            &[("OPENVIKING_AUTO_RECALL", auto_recall)],
        );
        assert!(out.contains(NOTE), "{id}: no private note in {out}");
        assert_eq!(connections.load(Ordering::SeqCst), 0, "{id}");
        assert_eq!(plugin.state(id)["private_turn"], true, "{id}");
        assert_eq!(fs::read_to_string(&snapshot).unwrap(), "untouched", "{id}");
    }

    let input = json!({"lastUserInput": "where is the spare key?", "initialNumSteps": 1,
        "invocationNum": 0});
    let recall_off = [("OPENVIKING_AUTO_RECALL", "0")];
    plugin.hook("pre-invocation", "public", &input, &recall_off);
    assert_eq!(plugin.state("public"), Value::Null, "nothing to store");
    let out = plugin.ask("public", "where is the spare key?", 1);
    assert!(!out.contains(NOTE), "{out}");
    assert!(
        connections.load(Ordering::SeqCst) > 0,
        "a public message does search"
    );
}

/// The turn is private when either copy of the user's message says so: the transcript can lag
/// behind `lastUserInput` or have it shortened, and `lastUserInput` can be missing. A lagging
/// transcript still ends with the previous turn, which says nothing about the new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn either_copy_of_the_message_makes_the_turn_private() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let earlier = [
        user(0, "#nomem PRIVATE question"),
        answer(1, "PRIVATE answer"),
    ];
    let with = |more: &[Value]| [&earlier[..], more].concat();
    let cases = [
        ("both", with(&[user(2, "#nomem hi")]), "#nomem hi", true),
        ("transcript-lags", with(&[]), "look #nomem", true),
        (
            "transcript-shortened",
            with(&[shortened(2, "a long mess")]),
            "a long message #nomem",
            true,
        ),
        ("typed-missing", with(&[user(2, "look #nomem")]), "", true),
        (
            "typed-differs",
            with(&[user(2, "look #nomem")]),
            "look",
            true,
        ),
        (
            "typed-differs-and-another-step-follows",
            with(&[user(2, "look #nomem"), system(3, "a note")]),
            "look",
            true,
        ),
        (
            "public-while-lagging",
            with(&[]),
            "where is the config?",
            false,
        ),
        (
            "public-after-a-cancelled-one",
            vec![user(1, "#nomem PRIVATE, cancelled")],
            "where is the config?",
            false,
        ),
        (
            "mentioned-by-the-model",
            with(&[user(2, "what do you do?"), answer(3, "I skip #nomem")]),
            "what do you do?",
            false,
        ),
    ];
    for (id, records, typed, private) in cases {
        write_state(&plugin.paths, id, json!({"private_turn": !private}));
        plugin.transcript(id, &records);
        let before = mock.search_hits.load(Ordering::SeqCst);
        let steps = if records.len() < 3 { 3 } else { records.len() };
        let out = plugin.ask(id, typed, steps as u64);
        assert_eq!(out.contains(NOTE), private, "{id}: {out}");
        assert_eq!(plugin.state(id)["private_turn"] == true, private, "{id}");
        if private {
            assert_eq!(mock.search_hits.load(Ordering::SeqCst), before, "{id}");
        }
    }
}

/// A private turn lasts until the user's next message, also when a finished background task
/// wakes the model in between, and the startup context still comes back after a compaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_turn_ends_with_the_next_message() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let mut records = vec![
        user(0, "public question"),
        json!({"step_index":1,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","content":"summary"}),
        user(2, "PRIVATE question #nomem"),
    ];
    plugin.transcript("c", &records);
    let input = json!({"lastUserInput": "PRIVATE question #nomem", "initialNumSteps": 3,
        "invocationNum": 0});
    let no_commit = [("OPENVIKING_AUTO_COMMIT_ON_COMPACT", "0")];
    let out = plugin.hook("pre-invocation", "c", &input, &no_commit);
    assert!(out.contains(NOTE), "{out}");
    assert!(
        out.contains("source=\\\"compaction\\\""),
        "the startup context holds nothing of the turn: {out}"
    );

    records.push(answer(3, "PRIVATE answer"));
    plugin.transcript("c", &records);
    let out = plugin.ask("c", "PRIVATE question #nomem", 4);
    assert_eq!(out, "{}", "the model was already told about this turn");
    assert_eq!(plugin.state("c")["private_turn"], true);
    assert_eq!(mock.search_hits.load(Ordering::SeqCst), 0);

    records.push(user(4, "public again"));
    plugin.transcript("c", &records);
    let out = plugin.ask("c", "public again", 5);
    assert!(out.contains("Recalled note for: public again"), "{out}");
    assert!(!out.contains(NOTE), "{out}");
    assert_ne!(plugin.state("c")["private_turn"], true);
}

/// With "Send Immediately", a message that the user sends while agy works joins the running
/// turn: agy reads it before its next step, and the number of the model call goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_that_joins_a_running_turn_is_private_too() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let records = [
        user(0, "public question"),
        call(1, "echo public"),
        output(2, "public output"),
        user(3, "by the way, PRIVATE #nomem"),
        call(4, "cat PRIVATE"),
        output(5, "PRIVATE output"),
        answer(6, "PRIVATE answer"),
    ];
    let next_call = |id: &str, number: u64, steps: usize, typed: &str| {
        plugin.transcript(id, &records[..steps]);
        let input = json!({"lastUserInput": typed, "initialNumSteps": steps,
            "invocationNum": number});
        plugin.hook("pre-invocation", id, &input, &[])
    };
    // agy names the new message or still the first one, and its transcript has the new one.
    for (id, typed) in [
        ("new", "by the way, PRIVATE #nomem"),
        ("first", "public question"),
    ] {
        next_call(id, 0, 1, "public question");
        let searches = mock.search_hits.load(Ordering::SeqCst);
        assert_eq!(next_call(id, 1, 3, "public question"), "{}", "{id}");
        assert_ne!(plugin.state(id)["private_turn"], true, "{id}");

        let out = next_call(id, 2, 4, typed);
        assert!(out.contains(NOTE), "{id}: {out}");
        assert_eq!(plugin.state(id)["private_turn"], true, "{id}");
        assert_eq!(plugin.state(id)["private_step"], json!([3]), "{id}");
        assert_eq!(next_call(id, 3, 6, typed), "{}", "{id}: told once");
        assert_eq!(mock.search_hits.load(Ordering::SeqCst), searches, "{id}");

        let task = format!("{id}-task");
        let input = json!({"rootConversationId": id, "lastUserInput": "task",
            "initialNumSteps": 1, "invocationNum": 0});
        plugin.hook("pre-invocation", &task, &input, &[]);
        assert_eq!(plugin.state(&task)["capture_off"], "private", "{id}");

        plugin.transcript(id, &records);
        plugin.worker(id, &[], &[]);
        assert_sent(&mock, id, &["public question", "public output"]);
        let shown = plugin.hook("post-invocation", id, &json!({"invocationNum": 4}), &[]);
        assert!(shown.contains("private turn"), "{id}: {shown}");
    }

    // A public message that joins changes nothing: recall belongs to the first call of a turn.
    let joined = user(3, "by the way, which port?");
    plugin.transcript("public", &[&records[..3], &[joined]].concat());
    let searches = mock.search_hits.load(Ordering::SeqCst);
    let input = json!({"lastUserInput": "by the way, which port?", "initialNumSteps": 4,
        "invocationNum": 2});
    assert_eq!(plugin.hook("pre-invocation", "public", &input, &[]), "{}");
    assert_eq!(mock.search_hits.load(Ordering::SeqCst), searches);
}

/// Another marker, or none, and nothing but the marker on its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_marker_can_be_changed_and_switched_off() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    for (id, marker, text, private) in [
        ("changed", "#geheim", "bitte #Geheim halten", true),
        ("changed-default", "#geheim", "bitte #nomem halten", false),
        ("off", "off", "please #nomem", false),
        ("empty", "", "please #nomem", false),
    ] {
        let records = [user(0, text), answer(1, "done")];
        plugin.transcript(id, &records[..1]);
        let envs = [("OPENVIKING_PRIVATE_MARKER", marker)];
        let input = json!({"lastUserInput": text, "initialNumSteps": 1, "invocationNum": 0});
        let out = plugin.hook("pre-invocation", id, &input, &envs);
        assert_eq!(out.contains(NOTE), private, "{id}: {out}");
        plugin.transcript(id, &records);
        plugin.worker(id, &[], &envs);
        let messages = if private { 0 } else { 2 };
        assert_eq!(sent(&mock, id).len(), messages, "{id}");
    }
}

/// A conversation that begins, continues and ends with a private turn.
fn conversation() -> Vec<Value> {
    vec![
        user(0, "#nomem PRIVATE-1 question"),
        answer(1, "PRIVATE-1 answer"),
        user(2, "public-1 question"),
        call(3, "echo public-1"),
        output(4, "public-1 output"),
        answer(5, "public-1 answer"),
        user(6, "PRIVATE-2 question #nomem"),
        call(7, "cat PRIVATE-2"),
        output(8, "PRIVATE-2 output"),
        answer(9, "PRIVATE-2 answer"),
        user(10, "public-2 question"),
        answer(11, "public-2 answer"),
        user(12, "PRIVATE-3 question (#nomem)"),
        call(13, "cat PRIVATE-3"),
        output(14, "PRIVATE-3 output"),
        answer(15, "PRIVATE-3 answer"),
    ]
}

const PUBLIC: [&str; 5] = [
    "public-1 question",
    "public-1 output",
    "public-1 answer",
    "public-2 question",
    "public-2 answer",
];

/// Wherever one run stops and the next one starts, only the public turns are captured, each
/// once, and only they count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_split_of_the_transcript_sends_a_private_turn() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let records = conversation();
    let check = |id: &str| {
        assert_sent(&mock, id, &PUBLIC);
        let state = plugin.state(id);
        assert_eq!(state["total_captured_turns"], PUBLIC.len(), "{id}");
        assert_eq!(state["uncommitted_turns"], PUBLIC.len(), "{id}");
        assert_eq!(state["cursor_in_private_turn"], true, "{id}");
        let transcript = plugin.temp.path().join(id).join("transcript.jsonl");
        let len = fs::metadata(transcript).unwrap().len();
        assert_eq!(state["last_byte_offset"], len, "{id}: the turn is settled");
    };
    for split in 1..=records.len() {
        let id = format!("split-{split}");
        plugin.transcript(&id, &records[..split]);
        plugin.worker(&id, &[], &[]);
        plugin.transcript(&id, &records);
        plugin.worker(&id, &[], &[]);
        check(&id);
    }
    for end in 1..=records.len() {
        plugin.transcript("every-record", &records[..end]);
        plugin.worker("every-record", &[], &[]);
    }
    check("every-record");
}

/// The offline queue is a file on disk that goes to the server later, so it holds no private
/// turn either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_turn_is_never_queued() {
    let mock = Arc::new(MockServerState::default());
    mock.fail_messages_503.store(true, Ordering::SeqCst);
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let records = conversation();
    for end in 1..=records.len() {
        plugin.transcript("offline", &records[..end]);
        plugin.worker("offline", &[], &[]);
    }
    let queue = fs::read_to_string(active_wal_path(&plugin.paths.plugin_data)).unwrap();
    assert!(!queue.contains("PRIVATE"), "{queue}");
    assert_eq!(queue.lines().count(), PUBLIC.len(), "{queue}");

    mock.fail_messages_503.store(false, Ordering::SeqCst);
    plugin.worker("offline", &[], &[]);
    assert_sent(&mock, "offline", &PUBLIC);
}

/// With nothing else to send, a private turn needs no request, so it creates no session, and
/// there is nothing to commit when the conversation goes idle.
#[test]
fn a_private_first_turn_creates_no_session() {
    let (url, connections) = counting_server();
    let plugin = Plugin::new(&url);
    let mut records = vec![user(0, "PRIVATE question #nomem"), answer(1, "PRIVATE")];
    let transcript = plugin.transcript("c", &records);
    plugin.worker("c", &[], &[]);
    plugin.worker("c", &["--finalize"], &[]);
    assert_eq!(connections.load(Ordering::SeqCst), 0);
    let state = plugin.state("c");
    assert_eq!(state["uncommitted_turns"], 0);
    assert_eq!(state["total_captured_turns"], 0);
    let len = fs::metadata(&transcript).unwrap().len();
    assert_eq!(state["last_byte_offset"], len, "the turn is settled");

    records.push(user(2, "public question"));
    plugin.transcript("c", &records);
    plugin.worker("c", &[], &[]);
    assert!(
        connections.load(Ordering::SeqCst) > 0,
        "a public turn is sent"
    );
}

/// agy can shorten a long message in the transcript and cut the marker off with it. The hook
/// reads the whole message, so the turn stays private whether the worker reads it before the
/// hook has decided, step by step, or together with the next one. A shortened public message
/// is captured.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shortened_message_keeps_its_marker() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let mut records = vec![user(0, "public-1 question"), answer(1, "public-1 answer")];
    let mut advance = |more: &[Value]| {
        records.extend_from_slice(more);
        plugin.transcript("c", &records);
        records.len() as u64
    };

    let steps = advance(&[shortened(2, "PRIVATE-1 que")]);
    plugin.worker("c", &[], &[]);
    let known = ["public-1 question", "public-1 answer"];
    assert_sent(&mock, "c", &known);
    let out = plugin.ask("c", "PRIVATE-1 question #nomem", steps);
    assert!(out.contains(NOTE), "{out}");
    advance(&[call(3, "cat PRIVATE-1"), output(4, "PRIVATE-1 output")]);
    plugin.worker("c", &[], &[]);
    advance(&[answer(5, "PRIVATE-1 answer")]);
    plugin.worker("c", &[], &[]);
    assert_sent(&mock, "c", &known);

    // agy starts no worker for a turn that ends in an error, so the next one reads all three.
    let steps = advance(&[shortened(6, "PRIVATE-2 que")]);
    plugin.ask("c", "PRIVATE-2 question #nomem", steps);
    advance(&[answer(7, "PRIVATE-2 answer")]);
    let steps = advance(&[shortened(8, "PRIVATE-3 que")]);
    plugin.ask("c", "PRIVATE-3 question #nomem", steps);
    advance(&[answer(9, "PRIVATE-3 answer")]);
    let steps = advance(&[shortened(10, "public-2 que")]);
    plugin.ask("c", "public-2 question", steps);
    advance(&[answer(11, "public-2 answer")]);
    plugin.worker("c", &[], &[]);
    let known = [&known[..], &["public-2 que", "public-2 answer"][..]].concat();
    assert_sent(&mock, "c", &known);

    // The user takes a private message back and sends a public one in its place.
    let steps = advance(&[shortened(12, "PRIVATE-4 que")]);
    plugin.ask("c", "PRIVATE-4 question #nomem", steps);
    records[12] = shortened(12, "public-3 que");
    plugin.transcript("c", &records);
    plugin.ask("c", "public-3 question", steps);
    records.push(answer(13, "public-3 answer"));
    plugin.transcript("c", &records);
    plugin.worker("c", &[], &[]);
    let known = [&known[..], &["public-3 que", "public-3 answer"][..]].concat();
    assert_sent(&mock, "c", &known);
}

/// Serves the endpoint for one message and runs `meanwhile` before it accepts one.
fn serve_while(
    listener: TcpListener,
    mock: Arc<MockServerState>,
    meanwhile: impl FnOnce() + Clone + Send + Sync + 'static,
) {
    let receive = move |state: State<Arc<MockServerState>>,
                        headers: HeaderMap,
                        session: AxumPath<String>,
                        body: Json<Value>| async move {
        if !state.fail_messages_503.load(Ordering::SeqCst) {
            task::spawn_blocking(meanwhile).await.unwrap();
        }
        handle_add_message(state, headers, session, body).await
    };
    let app = Router::new()
        .route("/api/v1/sessions/{session_id}/messages", post(receive))
        .with_state(mock);
    tokio::spawn(async move { axum::serve(listener, app).await });
}

/// A worker first sends what is queued, and the conversation goes on while it waits for the
/// server. What the hook stores by then counts for what the worker reads afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_sent_while_the_worker_is_busy_stays_private() {
    let mock = Arc::new(MockServerState::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let plugin = Arc::new(Plugin::new(&url));
    let public = ["public question", "public answer"];
    let records = [
        user(0, public[0]),
        answer(1, public[1]),
        shortened(2, "PRIVATE que"),
        answer(3, "PRIVATE answer"),
    ];
    plugin.transcript("c", &records[..2]);
    let (sender, went_on) = (plugin.clone(), Arc::new(AtomicBool::new(false)));
    let next_turn = move || {
        if !went_on.swap(true, Ordering::SeqCst) {
            sender.transcript("c", &records[..3]);
            sender.ask("c", "PRIVATE question #nomem", 3);
            sender.transcript("c", &records);
        }
    };
    serve_while(listener, mock.clone(), next_turn);

    mock.fail_messages_503.store(true, Ordering::SeqCst);
    plugin.worker("c", &[], &[]);
    assert_sent(&mock, "c", &[]);
    mock.fail_messages_503.store(false, Ordering::SeqCst);
    plugin.worker("c", &[], &[]);
    assert_sent(&mock, "c", &public);
    let state = plugin.state("c");
    assert_eq!(state["private_step"], json!([2]), "the hook did run");
    assert_eq!(state["cursor_in_private_turn"], true);
}

/// The model can give a subagent of an earlier turn a new task. Its worker may still be sending
/// then and holds the lock, so capture cannot be turned off; it has to skip the new task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_subagent_with_a_private_task_is_not_captured() {
    let mock = Arc::new(MockServerState::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let plugin = Arc::new(Plugin::new(&url));
    let public = ["public task", "public result"];
    let records = [
        user(0, public[0]),
        answer(1, public[1]),
        user(2, "PRIVATE task"),
        json!({"step_index":3,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","content":"PRIVATE summary"}),
        answer(4, "PRIVATE result"),
    ];
    let log = plugin.temp.path().join("debug.jsonl");
    plugin.transcript("root", &[user(0, "public question")]);
    plugin.ask("root", "public question", 1);
    plugin.transcript("sub", &records[..2]);
    let (sender, went_on, debug_log) = (
        plugin.clone(),
        Arc::new(AtomicBool::new(false)),
        log.clone(),
    );
    let next_task = move || {
        if !went_on.swap(true, Ordering::SeqCst) {
            sender.transcript(
                "root",
                &[user(0, "public question"), user(1, "#nomem PRIVATE")],
            );
            sender.ask("root", "#nomem PRIVATE", 2);
            sender.transcript("sub", &records[..4]);
            let input = json!({"rootConversationId": "root", "lastUserInput": "PRIVATE task",
                "initialNumSteps": 4, "invocationNum": 0});
            let debug = [
                ("OPENVIKING_DEBUG", "1"),
                ("OPENVIKING_DEBUG_LOG", debug_log.to_str().unwrap()),
            ];
            assert_eq!(sender.hook("pre-invocation", "sub", &input, &debug), "{}");
            sender.transcript("sub", &records);
        }
    };
    serve_while(listener, mock.clone(), next_task);

    let of_root = ["--root-conversation-id", "root"];
    mock.fail_messages_503.store(true, Ordering::SeqCst);
    plugin.worker("sub", &of_root, &[]);
    mock.fail_messages_503.store(false, Ordering::SeqCst);
    plugin.worker("sub", &of_root, &[]);
    assert_sent(&mock, "sub", &public);
    let state = plugin.state("sub");
    assert_eq!(
        state["capture_off"],
        Value::Null,
        "the worker held the lock"
    );
    assert_eq!(state["private_step"], json!([2]));
    let log = fs::read_to_string(&log).unwrap();
    assert!(log.contains("private_subagent"), "{log}");
    assert!(!log.contains("compaction_commit_spawned"), "{log}");

    let input = json!({"rootConversationId": "root", "terminationReason": "NO_TOOL_CALL"});
    plugin.hook("stop", "sub", &input, &[]);
    assert_eq!(plugin.state("sub")["capture_off"], "private");
}

/// The user can take a message back, add the marker and send it again. agy then writes other
/// records over the ones the cursor had passed, so the cursor can stand anywhere in the
/// private turn, or past its end, while the state still describes the old text. When agy has
/// also cut the marker off, only the hook knows it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_sent_again_as_private_is_not_captured() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let known = ["public question", "public answer", "draft", "draft answer"];
    let first = [user(0, known[0]), answer(1, known[1])];
    let draft = [user(2, known[2]), answer(3, &known[3].repeat(20))];
    let size = |records: &[Value]| {
        records
            .iter()
            .map(|r| r.to_string().len() + 1)
            .sum::<usize>()
    };
    let message = |cut: bool, padding: usize| {
        let padding = "x".repeat(padding);
        if cut {
            shortened(2, &format!("PRIVATE {padding}"))
        } else {
            user(2, &format!("PRIVATE #nomem {padding}"))
        }
    };
    for cut in [false, true] {
        let boundary = size(&draft) - size(&[message(cut, 0)]);
        for (cursor, padding, private_answer) in [
            ("in-the-message", boundary + 50, "PRIVATE answer"),
            ("after-the-message", boundary, "PRIVATE answer"),
            ("in-the-answer", 0, &*"PRIVATE answer ".repeat(40)),
            ("past-the-end", 0, "PRIVATE"),
        ] {
            let id = format!("cursor-{cursor}{}", if cut { "-cut" } else { "" });
            plugin.transcript(&id, &[&first[..], &draft[..]].concat());
            plugin.worker(&id, &[], &[]);
            assert_sent(&mock, &id, &known);

            let mut records = first.to_vec();
            records.push(message(cut, padding));
            if cut {
                plugin.transcript(&id, &records);
                plugin.ask(&id, "PRIVATE #nomem", 3);
            }
            records.push(answer(3, private_answer));
            plugin.transcript(&id, &records);
            plugin.worker(&id, &[], &[]);
            records.push(answer(4, "PRIVATE afterthought"));
            plugin.transcript(&id, &records);
            plugin.worker(&id, &[], &[]);
            assert_sent(&mock, &id, &known);
        }
    }
}

/// The rest of a private turn stays out also when the message is out of reach: the user has
/// switched the marker off meanwhile, or a large output stands between it and the cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cursor_remembers_that_it_stands_in_a_private_turn() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    for (id, marker, output_size) in [
        ("switched-off", "off", 1),
        ("far-back", "#nomem", 3 * 1024 * 1024),
    ] {
        let mut records = vec![
            user(0, "PRIVATE question #nomem"),
            call(1, "cat PRIVATE"),
            output(2, &"x".repeat(output_size)),
        ];
        plugin.transcript(id, &records);
        plugin.worker(id, &[], &[]);
        records.push(answer(3, "PRIVATE answer"));
        let public = ["public question", "public answer"];
        records.extend([user(4, public[0]), answer(5, public[1])]);
        plugin.transcript(id, &records);
        plugin.worker(id, &[], &[("OPENVIKING_PRIVATE_MARKER", marker)]);
        assert_sent(&mock, id, &public);
    }
}

/// A subagent of a private turn is a conversation of its own, with an id and a transcript that
/// say nothing about the marker. Its hook reads the state of the conversation it belongs to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagents_of_a_private_turn_are_not_captured() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let subagent = |id: &str, invocation: u64| {
        plugin.transcript(id, &[user(0, "task"), answer(1, "result")]);
        let input = json!({"rootConversationId": "root", "lastUserInput": "task",
            "initialNumSteps": 1, "invocationNum": invocation});
        assert_eq!(plugin.hook("pre-invocation", id, &input, &[]), "{}", "{id}");
    };
    let captured = |id: &str| {
        plugin.worker(id, &["--root-conversation-id", "root"], &[]);
        sent(&mock, id).len()
    };

    plugin.transcript("root", &[user(0, "#nomem PRIVATE question")]);
    plugin.ask("root", "#nomem PRIVATE question", 1);
    subagent("of-private", 0);
    let state = plugin.state("of-private");
    assert_eq!(state["capture_off"], "private");
    let path = plugin.temp.path().join("of-private/transcript.jsonl");
    assert_eq!(state["transcript_path"], json!(path), "for the sweep");
    assert_eq!(captured("of-private"), 0);

    // Another process holds the subagent's lock, so the mark waits for its next hook. A worker
    // started meanwhile would only wait for the lock and then capture the subagent.
    let locks = plugin.paths.plugin_data.join("locks");
    fs::create_dir_all(&locks).unwrap();
    let busy = fs::File::create(locks.join("busy.lock")).unwrap();
    busy.lock().unwrap();
    subagent("busy", 0);
    let log = plugin.temp.path().join("debug.jsonl");
    let debug = [
        ("OPENVIKING_DEBUG", "1"),
        ("OPENVIKING_DEBUG_LOG", log.to_str().unwrap()),
    ];
    let stop = json!({"rootConversationId": "root", "terminationReason": "NO_TOOL_CALL"});
    plugin.hook("stop", "busy", &stop, &debug);
    let log = fs::read_to_string(&log).unwrap();
    assert!(!log.contains("spawned_worker"), "{log}");
    assert_eq!(plugin.state("busy")["capture_off"], Value::Null);
    busy.unlock().unwrap();
    subagent("busy", 1);
    assert_eq!(plugin.state("busy")["capture_off"], "private");

    // The hook before its only model call timed out, so the one after it has to notice.
    plugin.transcript("missed", &[user(0, "task"), answer(1, "result")]);
    assert_eq!(plugin.hook("stop", "missed", &stop, &[]), "{}");
    assert_eq!(plugin.state("missed")["capture_off"], "private");
    assert_eq!(captured("missed"), 0);

    plugin.transcript(
        "root",
        &[user(0, "#nomem"), answer(1, "ok"), user(2, "public")],
    );
    plugin.ask("root", "public", 3);
    subagent("of-public", 0);
    assert_eq!(plugin.state("of-public")["capture_off"], Value::Null);
    assert_eq!(captured("of-public"), 2);
    subagent("of-private", 1);
    assert_eq!(captured("of-private"), 0, "the mark outlives the turn");
}

/// What a private turn says is not sent, but a password it states is still removed from the
/// public turns captured with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redaction_learns_from_private_turns() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    plugin.transcript(
        "c",
        &[
            user(0, "PRIVATE: the root password is Zx81-Qwerty #nomem"),
            answer(1, "PRIVATE, noted"),
            user(2, "is the box up?"),
            answer(3, "Yes, Zx81-Qwerty still works."),
        ],
    );
    plugin.worker("c", &[], &[("OPENVIKING_REDACT_SECRETS", "1")]);
    let expected = ["is the box up?", "Yes, [REDACTED:password] still works."];
    assert_sent(&mock, "c", &expected);
}

/// `captureMode: keyword` keeps a batch when the user said something worth remembering. Words
/// in a private message do not count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyword_mode_looks_at_public_messages_only() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let envs = [("OPENVIKING_CAPTURE_MODE", "keyword")];
    let mut records = vec![
        user(0, "#nomem remember that PRIVATE"),
        answer(1, "PRIVATE"),
        user(2, "run the tests"),
        answer(3, "they pass"),
    ];
    plugin.transcript("c", &records);
    plugin.worker("c", &[], &envs);
    assert_sent(&mock, "c", &[]);

    let expected = ["remember that ports start at 8000", "noted"];
    records.extend([user(4, expected[0]), answer(5, expected[1])]);
    records.extend([user(6, "#nomem PRIVATE"), answer(7, "PRIVATE")]);
    plugin.transcript("c", &records);
    plugin.worker("c", &[], &envs);
    assert_sent(&mock, "c", &expected);
}

/// The line after the answer is the user's only sign that the marker was recognized. It takes
/// the place of the source summary and appears once.
#[test]
fn the_answer_of_a_private_turn_is_followed_by_one_line() {
    let plugin = Plugin::new("http://127.0.0.1:9");
    let line = "OpenViking: private turn, not recalled and not saved";
    let lookup = json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
        {"name":"call_mcp_tool","args":{"ServerName":"openviking","ToolName":"find","Arguments":{"query":"key"}}}
    ]});
    let records = [
        user(0, "look the key up #nomem"),
        lookup,
        output(2, "1 hit"),
        answer(3, "It is under the mat."),
        user(4, "thanks"),
        answer(5, "You are welcome."),
    ];
    let finish = |id: &str, envs: &[(&str, &str)]| {
        let input = json!({"lastUserInput": "", "invocationNum": 1});
        plugin.hook("post-invocation", id, &input, envs)
    };
    for (id, envs, shown) in [
        ("notice", vec![], true),
        ("footer", vec![("OPENVIKING_USAGE_OUTPUT", "footer")], false),
        ("off", vec![("OPENVIKING_USAGE_VIEW", "off")], false),
    ] {
        plugin.transcript(id, &records[..1]);
        plugin.ask(id, "look the key up #nomem", 1);
        plugin.transcript(id, &records[..4]);
        let first = finish(id, &envs);
        if shown {
            let shown: Value = serde_json::from_str(&first).unwrap();
            let step = &shown["injectSteps"][0]["systemMessage"];
            assert_eq!(step["metadata"]["user_markdown"], line, "{id}: {first}");
            assert_eq!(step["systemMessage"], "", "{id}: the model sees nothing");
        } else {
            assert_eq!(first, "{}", "{id}");
        }
        assert_eq!(finish(id, &envs), "{}", "{id}: once per turn");
    }

    // Also when the hook at the start of the next turn timed out and stored nothing.
    for (id, hook_ran) in [("next", true), ("next-without-a-hook", false)] {
        plugin.transcript(id, &records[..1]);
        plugin.ask(id, "look the key up #nomem", 1);
        plugin.transcript(id, &records[..5]);
        if hook_ran {
            plugin.ask(id, "thanks", 5);
        }
        plugin.transcript(id, &records);
        assert_eq!(finish(id, &[]), "{}", "{id}: the turn is public");
    }
}

/// The sweep deletes state that was idle for 30 days and that nothing depends on any more. When
/// agy shortened a private message, only the state knows the marker, so it stays as long as the
/// transcript does, or for good when agy did not name the transcript.
#[test]
fn the_sweep_keeps_what_a_shortened_message_has_lost() {
    let plugin = Plugin::new("http://127.0.0.1:9");
    let transcript = plugin.transcript("c", &[shortened(0, "PRIVATE que"), answer(1, "PRIVATE")]);
    let deleted = plugin.temp.path().join("deleted.jsonl");
    for (id, steps, path) in [
        ("resumable", json!([0]), Some(&transcript)),
        ("transcript-unknown", json!([0]), None),
        ("transcript-deleted", json!([0]), Some(&deleted)),
        ("public", json!([]), None),
    ] {
        write_state(
            &plugin.paths,
            id,
            json!({"private_step": steps, "transcript_path": path,
                "last_byte_offset": path.map_or(0, |_| fs::metadata(&transcript).unwrap().len()),
                "updated_at_ms": now_ms() - 40 * 24 * 60 * 60 * 1000}),
        );
    }
    let cwd = plugin.temp.path().display().to_string();
    let out = run_with(&["sweep", "--cwd", &cwd], &plugin.envs(&[]));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    for id in ["resumable", "transcript-unknown"] {
        assert_eq!(plugin.state(id)["private_step"], json!([0]), "{id}");
    }
    for id in ["transcript-deleted", "public"] {
        assert_eq!(
            plugin.state(id),
            Value::Null,
            "{id}: nothing is left to protect"
        );
    }
}

#[test]
fn status_and_doctor_show_the_marker() {
    let plugin = Plugin::new("http://127.0.0.1:9");
    let cwd = plugin.temp.path().display().to_string();
    for (marker, text, json) in [
        (None, "private marker #nomem", json!("#nomem")),
        (Some("#geheim"), "private marker #geheim", json!("#geheim")),
        (Some("off"), "private marker off", Value::Null),
    ] {
        let envs: Vec<_> = marker
            .iter()
            .map(|marker| ("OPENVIKING_PRIVATE_MARKER", *marker))
            .collect();
        for command in ["status", "doctor"] {
            let run = |more: &[&str]| {
                let args = [&[command, "--offline", "--cwd", &cwd][..], more].concat();
                run_with(&args, &plugin.envs(&envs)).stdout
            };
            let shown = run(&[]);
            assert!(shown.contains(text), "{command}: no {text:?} in {shown}");
            let report: Value = serde_json::from_str(&run(&["--json"])).unwrap();
            assert_eq!(report["private_marker"], json, "{command}");
        }
    }
}
