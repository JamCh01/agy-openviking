//! `recallOnError`: after a command of the newest model step failed with an error message, the
//! next model call gets notes from earlier sessions that mention the same terms.

use super::*;

/// Turns the feature on; a call without it is about the default.
const ON: (&str, &str) = ("OPENVIKING_RECALL_ON_ERROR", "1");

const LINKER_OUTPUT: &str = "   Compiling demo v0.1.0 (/work/demo)\n\
     error: linker `cc` not found\n  |\n  \
     = note: No such file or directory (os error 2)\n\n\
     error: aborting due to 1 previous error\n";

/// A server that records the search requests and answers them as the test says, and a temporary
/// home configured for it.
pub(super) struct Bench {
    /// The last segment of the path and the body of every request under `/api/v1/search/`.
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    pub(super) reply: Arc<Mutex<(u16, Value)>>,
    pub(super) delay_ms: Arc<AtomicUsize>,
    pub(super) temp: TempDir,
    paths: TestConfigPaths,
    _server: SpawnedServer,
}

impl Bench {
    pub(super) async fn start(entries: &Value) -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reply = Arc::new(Mutex::new((200, Value::Null)));
        let delay_ms = Arc::new(AtomicUsize::new(0));
        let handler = {
            let (requests, reply, delay_ms) = (
                Arc::clone(&requests),
                Arc::clone(&reply),
                Arc::clone(&delay_ms),
            );
            move |AxumPath(endpoint): AxumPath<String>, Json(body): Json<Value>| {
                requests.lock().unwrap().push((endpoint, body));
                let (status, body) = reply.lock().unwrap().clone();
                let delay = delay_ms.load(Ordering::SeqCst) as u64;
                async move {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    (StatusCode::from_u16(status).unwrap(), Json(body))
                }
            }
        };
        let extra = Router::new().route("/notes/api/v1/search/{endpoint}", post(handler));
        let server = spawn_mock_ov_server_with(Arc::default(), extra).await;
        let temp = TempDir::new().unwrap();
        let paths = setup_test_ovcli(
            temp.path(),
            &format!("http://{}/notes", server.addr),
            "user-key-0123",
        );
        let bench = Self {
            requests,
            reply,
            delay_ms,
            temp,
            paths,
            _server: server,
        };
        bench.answer(entries);
        bench
    }

    /// The entries every later search returns.
    pub(super) fn answer(&self, entries: &Value) {
        *self.reply.lock().unwrap() =
            (200, json!({"status": "ok", "result": {"entries": entries}}));
    }

    /// The body of every search so far. Nothing may ask an older search endpoint.
    pub(super) fn searches(&self) -> Vec<Value> {
        let requests = self.requests.lock().unwrap();
        for (endpoint, body) in requests.iter() {
            assert_eq!(endpoint, "search", "{body}");
        }
        requests.iter().map(|(_, body)| body.clone()).collect()
    }

    pub(super) fn transcript(&self, id: &str) -> PathBuf {
        self.temp.path().join(format!("{id}.jsonl"))
    }

    pub(super) fn state(&self, id: &str) -> Value {
        let path = self.paths.plugin_data.join(format!("state/{id}.json"));
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    /// What agy passes to `PreInvocation` before the second model call of a turn, when the
    /// conversation has `steps` steps.
    pub(super) fn input(&self, id: &str, steps: usize) -> Value {
        json!({"conversationId": id, "cwd": self.temp.path(), "transcriptPath": self.transcript(id),
            "invocationNum": 1, "initialNumSteps": steps, "lastUserInput": "Fix the build"})
    }

    pub(super) fn run(&self, event: &str, input: &Value, extra: &[(&str, &str)]) -> Value {
        let envs = worker_envs(self.temp.path(), &self.paths);
        let mut refs: Vec<(&str, &str)> =
            envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        refs.extend_from_slice(extra);
        let out = run_hook_cmd(&["hook", event], &input.to_string(), &refs);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        serde_json::from_str(&out.stdout).unwrap()
    }

    /// Runs `PreInvocation` and returns the injected message, empty when there is none.
    pub(super) fn hook(&self, input: &Value, extra: &[(&str, &str)]) -> String {
        injected(&self.run("pre-invocation", input, extra))
    }

    /// Runs `PreInvocation` for the model call that follows `steps`.
    pub(super) fn next_call(&self, id: &str, steps: &[Value], extra: &[(&str, &str)]) -> String {
        write_transcript(&self.transcript(id), steps);
        self.hook(&self.input(id, steps.len()), extra)
    }
}

/// The text of the one system message a reply may carry, empty for `{}`.
fn injected(reply: &Value) -> String {
    if *reply == json!({}) {
        return String::new();
    }
    let steps = reply["injectSteps"].as_array().unwrap();
    assert_eq!(steps.len(), 1, "{reply}");
    steps[0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap()
        .to_string()
}

pub(super) fn prompt(step: u64) -> Value {
    json!({"step_index":step,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"Fix the build"})
}

/// A model step that runs `commands` at the same time.
fn runs(step: u64, commands: &[&str]) -> Value {
    let calls: Vec<Value> = commands
        .iter()
        .map(|command| json!({"name":"run_command","args":{"CommandLine":command}}))
        .collect();
    json!({"step_index":step,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":calls})
}

pub(super) fn result(step: u64, text: &str) -> Value {
    json!({"step_index":step,"type":"GENERIC","status":"DONE",
        "content":format!("Created At: 2026-12-24T03:00:00Z\nCompleted At: 2026-12-24T03:00:02Z\n{text}")})
}

pub(super) fn exited(step: u64, code: i64, output: &str) -> Value {
    result(
        step,
        &format!("Command exited with code {code}.\n\nCommand output:\n{output}"),
    )
}

/// A turn whose newest model step ran `command`, which failed.
fn failure(command: &str, code: i64, output: &str) -> Vec<Value> {
    vec![prompt(0), runs(1, &[command]), exited(2, code, output)]
}

pub(super) fn note(name: &str, text: &str) -> Value {
    json!({"uri": note_uri(name), "category": "experiences", "detail": "content", "score": 0.7, "text": text})
}

pub(super) fn note_uri(name: &str) -> String {
    format!("viking://user/alice/memories/experiences/{name}.md")
}

fn linker_note() -> Value {
    note(
        "linker",
        "Cargo needs the linker cc: install build-essential.",
    )
}

/// Off by default. Turned on, a failed command gives one search with exactly this body and one
/// message with the note. The same failure gives no second search, even in another folder and
/// with other numbers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_command_is_searched_for_once() {
    let bench = Bench::start(&json!([linker_note()])).await;
    let steps = failure("cargo build", 101, LINKER_OUTPUT);
    assert_eq!(bench.next_call("off", &steps, &[]), "");
    assert_eq!(bench.searches(), Vec::<Value>::new(), "off by default");

    let message = bench.next_call("on", &steps, &[ON]);
    assert_eq!(
        bench.searches(),
        [json!({
            "query": "cargo build\nerror: linker `cc` not found\n\
                = note: No such file or directory (os error 2)\n\
                error: aborting due to 1 previous error",
            "mode": "context",
            "quotas": {"experiences": 5},
            "max_tokens": 1500,
            "score_threshold": 0.35,
            "query_expansion": "off",
        })]
    );
    assert!(
        message.starts_with("<openviking-context source=\"command-error\">\n"),
        "{message}"
    );
    assert!(
        message.ends_with(
            "\nA command exited with code 101. Notes from earlier sessions that mention the \
             same terms;\nthey may not apply here:\n\
             - viking://user/alice/memories/experiences/linker.md\n  \
             Cargo needs the linker cc: install build-essential.\n</openviking-context>"
        ),
        "{message}"
    );

    assert_eq!(bench.next_call("on", &steps, &[ON]), "");
    assert_eq!(bench.searches().len(), 1);

    let failed_in = |folder: &str, seconds: u32| {
        let output = format!("error: linker cannot open {folder}/demo.o after {seconds} s");
        failure("cargo build", 101, &output)
    };
    let first = bench.next_call("moved", &failed_in("/work/demo", 2), &[ON]);
    assert!(first.contains("linker.md"), "{first}");
    let again = bench.next_call("moved", &failed_in("/tmp/copy-7", 13), &[ON]);
    assert_eq!(again, "");
    assert_eq!(bench.searches().len(), 2);
}

/// The peer scope and the score threshold follow the settings.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_search_follows_the_recall_settings() {
    let bench = Bench::start(&json!([linker_note()])).await;
    let steps = failure("cargo build", 101, "error: linker `cc` not found");
    let settings = [
        ON,
        ("OPENVIKING_RECALL_PEER_SCOPE", "actor"),
        ("OPENVIKING_SCORE_THRESHOLD", "0.5"),
        (
            "OPENVIKING_RECALL_QUERY_FILTERS",
            r#"["s/`(\\w+)`/<$1>/g"]"#,
        ),
    ];
    assert!(bench.next_call("c", &steps, &settings).contains("linker"));
    let searches = bench.searches();
    assert_eq!(searches[0]["peer_scope"], "actor");
    assert_eq!(searches[0]["score_threshold"], 0.5);
    assert_eq!(
        searches[0]["query"],
        "cargo build\nerror: linker <cc> not found"
    );

    // A drop rule keeps a query on this machine, as it does for the recall of a prompt.
    let log = bench.temp.path().join("debug.log");
    let settings = [
        ON,
        ("OPENVIKING_RECALL_QUERY_FILTERS", r#"["d/linker/"]"#),
        ("OPENVIKING_DEBUG", "1"),
        ("OPENVIKING_DEBUG_LOG", log.to_str().unwrap()),
    ];
    assert_eq!(bench.next_call("dropped", &steps, &settings), "");
    assert_eq!(bench.searches().len(), 1);
    let log = fs::read_to_string(log).unwrap();
    assert!(log.contains(r#"{"reason":"query filter"}"#), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn five_searches_are_the_limit_of_a_conversation() {
    let bench = Bench::start(&json!([])).await;
    let targets = [
        "alpha", "bravo", "charlie", "delta", "golf", "hotel", "india",
    ];
    for (n, target) in targets.iter().enumerate() {
        let steps = failure("make", 2, &format!("error: target {target} is broken"));
        bench.next_call("busy", &steps, &[ON]);
        assert_eq!(bench.searches().len(), (n + 1).min(5), "after {target}");
    }
    assert_eq!(
        bench.state("busy")["error_searches"]
            .as_array()
            .map(Vec::len),
        Some(5)
    );
    let steps = failure("make", 2, "error: target alpha is broken");
    bench.next_call("other", &steps, &[ON]);
    assert_eq!(bench.searches().len(), 6, "each conversation has its own");
}

/// What agy says about the exit code decides, never what the command printed; and only an
/// output with an error message is worth a search.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_non_zero_exit_with_an_error_message_counts() {
    let bench = Bench::start(&json!([])).await;
    let says = |text: &str| result(2, text);
    let with = |mut record: Value, key: &str, value: Value| {
        record[key] = value;
        record
    };
    let cases = [
        ("a failure", exited(2, 1, "error: disk quota"), true),
        ("killed by a signal", exited(2, -1, "fatal: killed"), true),
        (
            "exit code 0 with an error in the output",
            says("Command completed successfully.\n\nCommand output:\nerror: 0 found"),
            false,
        ),
        (
            "the sentence inside the output",
            says("Command completed successfully.\n\nCommand output:\nCommand exited with code 1.\n\nCommand output:\nerror: disk quota"),
            false,
        ),
        (
            "output first, no heading",
            says("Command output:\nCommand exited with code 1.\nerror: disk quota"),
            false,
        ),
        (
            "exit_code on the record alone",
            with(says("Command failed.\n\nCommand output:\nerror: disk quota"), "exit_code", json!(3)),
            true,
        ),
        (
            "exit_code 0 on the record outranks the text",
            with(exited(2, 1, "error: disk quota"), "exit_code", json!(0)),
            false,
        ),
        (
            "a shortened output",
            says("The tool's output was truncated due to being too long. You can find the full output in a file at /tmp/log.txt.\n\nHere is a preview with the middle of the output truncated:\nCommand exited with code 1.\n\nCommand output:\nstart\n<truncated 900 of 1900 bytes from the middle of the output>\nerror: disk quota"),
            true,
        ),
        (
            "the tool itself failed",
            with(exited(2, 1, "error: disk quota"), "status", json!("ERROR")),
            false,
        ),
        ("still running", with(exited(2, 1, "error: disk quota"), "status", json!("RUNNING")), false),
        ("grep without a match", exited(2, 1, ""), false),
        ("diff with differences", exited(2, 1, "1c1\n< a\n---\n> b\n"), false),
        ("an error message in Chinese", exited(2, 1, "链接失败：找不到 libssl"), true),
    ];
    for (n, (name, record, searched)) in cases.into_iter().enumerate() {
        let before = bench.searches().len();
        let steps = [prompt(0), runs(1, &["./check widgets"]), record];
        bench.next_call(&format!("case-{n}"), &steps, &[ON]);
        assert_eq!(
            bench.searches().len() - before,
            usize::from(searched),
            "{name}"
        );
    }
}

/// Only the results of the newest model step count, and only those of `run_command`. With
/// several failures the last one with an error message is searched for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_failure_of_the_newest_model_step_counts() {
    let bench = Bench::start(&json!([])).await;
    let disk = |step| exited(step, 1, "error: disk quota");
    let fine = |step| {
        result(
            step,
            "Command completed successfully.\n\nCommand output:\nok",
        )
    };
    let other_tool = json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE",
        "tool_calls":[{"name":"manage_task","args":{"Action":"status"}}]});
    let answer = json!({"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"The disk is full."});
    let cases = [
        (
            "one of two",
            vec![prompt(0), runs(1, &["./a", "./b"]), disk(2), fine(3)],
            Some("./a"),
        ),
        (
            "the other of two",
            vec![prompt(0), runs(1, &["./a", "./b"]), fine(2), disk(3)],
            Some("./b"),
        ),
        (
            "both",
            vec![prompt(0), runs(1, &["./a", "./b"]), disk(2), disk(3)],
            Some("./b"),
        ),
        (
            "results written out of order",
            vec![prompt(0), runs(1, &["./a", "./b"]), fine(3), disk(2)],
            Some("./a"),
        ),
        (
            "a grep without a match is no failure",
            vec![
                prompt(0),
                runs(1, &["./a", "grep x"]),
                disk(2),
                exited(3, 1, ""),
            ],
            Some("./a"),
        ),
        (
            "an older step",
            vec![
                prompt(0),
                runs(1, &["./a"]),
                disk(2),
                runs(3, &["./b"]),
                fine(4),
            ],
            None,
        ),
        ("another tool", vec![prompt(0), other_tool, disk(2)], None),
        (
            "no word that a note could share",
            vec![
                prompt(0),
                runs(1, &["./a"]),
                exited(2, 1, "error: command failed"),
            ],
            None,
        ),
        (
            "an answer came after it",
            vec![prompt(0), runs(1, &["./a"]), disk(2), answer],
            None,
        ),
    ];
    for (n, (name, steps, command)) in cases.into_iter().enumerate() {
        let before = bench.searches().len();
        bench.next_call(&format!("case-{n}"), &steps, &[ON]);
        let queries: Vec<String> = bench.searches()[before..]
            .iter()
            .map(|body| body["query"].as_str().unwrap().to_string())
            .collect();
        let expected: Vec<String> = command
            .iter()
            .map(|command| format!("{command}\nerror: disk quota"))
            .collect();
        assert_eq!(queries, expected, "{name}");
    }

    // agy can shorten the text in `transcript.jsonl`; the full one is next to it.
    let full = bench.temp.path().join("transcript_full.jsonl");
    write_transcript(&full, &failure("./a", 1, "error: disk quota of alice"));
    let shortened = failure("./a", 1, "error: disk");
    bench.next_call("transcript", &shortened, &[ON]);
    assert_eq!(
        bench.searches().last().unwrap()["query"],
        "./a\nerror: disk quota of alice"
    );
}

/// The first call of a turn recalls for the prompt. A subagent, a conversation without recall
/// and a bypassed one get nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runs_only_where_recall_does_and_only_in_the_middle_of_a_turn() {
    let bench = Bench::start(&json!([])).await;
    let failed = failure("cargo build", 101, "error: linker `cc` not found");
    let query = |id: &str, later: &[Value], change: (&str, Value), extra: &[(&str, &str)]| {
        let steps = [&failed, later].concat();
        write_transcript(&bench.transcript(id), &steps);
        let mut input = bench.input(id, steps.len());
        input[change.0] = change.1;
        let before = bench.searches().len();
        bench.hook(&input, &[&[ON], extra].concat());
        bench.searches()[before..]
            .iter()
            .map(|body| body["query"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let nothing: [String; 0] = [];
    let same = || ("cwd", json!(bench.temp.path()));
    assert_eq!(
        query("middle", &[], same(), &[]),
        ["cargo build\nerror: linker `cc` not found"]
    );
    assert_eq!(
        query("first", &[prompt(3)], ("invocationNum", json!(0)), &[]),
        ["Fix the build"]
    );
    assert_eq!(
        query(
            "subagent",
            &[],
            ("rootConversationId", json!("parent")),
            &[]
        ),
        nothing
    );
    for (id, off) in [
        ("no-recall", ("OPENVIKING_AUTO_RECALL", "0")),
        ("bypassed", ("OPENVIKING_BYPASS_SESSION", "1")),
    ] {
        assert_eq!(query(id, &[], same(), &[off]), nothing);
    }
}

/// A command of a private turn is not searched for, also when a message that joins the running
/// turn makes it private. The next turn is searched for again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_turn_is_not_searched_for() {
    let bench = Bench::start(&json!([linker_note()])).await;
    let failed = |first: u64| {
        vec![
            prompt(first),
            runs(first + 1, &["cargo build"]),
            exited(first + 2, 101, LINKER_OUTPUT),
        ]
    };
    let call = |id: &str, steps: &[Value], invocation: u64, typed: &str| {
        write_transcript(&bench.transcript(id), steps);
        let mut input = bench.input(id, steps.len());
        input["invocationNum"] = json!(invocation);
        input["lastUserInput"] = json!(typed);
        bench.hook(&input, &[ON])
    };
    let steps = failed(0);
    let note = call("private", &steps[..1], 0, "#nomem Fix the build");
    assert!(note.contains("source=\"private-turn\""), "{note}");
    assert_eq!(call("private", &steps, 1, "#nomem Fix the build"), "");
    assert_eq!(bench.searches(), Vec::<Value>::new());

    let steps = [steps, failed(3)].concat();
    call("private", &steps[..4], 0, "Fix the build");
    assert_eq!(bench.searches().len(), 1, "the prompt");
    let notes = call("private", &steps, 1, "Fix the build");
    assert!(notes.contains("source=\"command-error\""), "{notes}");
    assert_eq!(bench.searches().len(), 2);

    let steps = failed(0);
    call("joined", &steps[..1], 0, "Fix the build");
    let note = call("joined", &steps, 1, "#nomem and use the new key");
    assert!(note.contains("source=\"private-turn\""), "{note}");
    assert_eq!(call("joined", &steps, 2, "#nomem and use the new key"), "");
    assert_eq!(bench.searches().len(), 3, "the prompt alone");
}

/// agy can start the hook before the last result is in the transcript, so the hook reads it
/// again for 300 ms.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waits_for_a_result_that_is_not_written_yet() {
    let bench = Bench::start(&json!([linker_note()])).await;
    let steps = failure("cargo build", 101, LINKER_OUTPUT);
    let (late, written) = steps.split_last().unwrap();
    // The result is appended once the hook logs that it waits. A loaded machine can take longer
    // for that than the hook waits, so there are several tries.
    for n in 0..20 {
        let id = format!("late-{n}");
        let log = bench.temp.path().join(format!("{id}.log"));
        write_transcript(&bench.transcript(&id), written);
        let input = bench.input(&id, steps.len());
        let envs = [
            ON,
            ("OPENVIKING_DEBUG", "1"),
            ("OPENVIKING_DEBUG_LOG", log.to_str().unwrap()),
        ];
        let message = thread::scope(|scope| {
            let hook = scope.spawn(|| bench.hook(&input, &envs));
            let waits =
                || fs::read_to_string(&log).is_ok_and(|log| log.contains("transcript_behind"));
            while !hook.is_finished() && !waits() {
                thread::sleep(Duration::from_millis(2));
            }
            let mut file = OpenOptions::new()
                .append(true)
                .open(bench.transcript(&id))
                .unwrap();
            file.write_all(format!("{late}\n").as_bytes()).unwrap();
            hook.join().unwrap()
        });
        if !message.is_empty() {
            assert!(message.contains("linker.md"), "{message}");
            assert_eq!(bench.searches().len(), 1);
            return;
        }
    }
    panic!("no try was searched for");
}

/// While steps are missing, the newest one on disk is not the newest one, so its failure is not
/// searched for; nor is a result agy is still writing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transcript_that_stays_behind_is_not_searched_for() {
    let bench = Bench::start(&json!([linker_note()])).await;
    let steps = failure("cargo build", 101, LINKER_OUTPUT);
    write_transcript(&bench.transcript("behind"), &steps);
    let missing_two = bench.input("behind", steps.len() + 2);
    assert_eq!(bench.hook(&missing_two, &[ON]), "");

    let half_written = bench.input("half", steps.len());
    write_transcript(&bench.transcript("half"), &steps);
    let whole = fs::read_to_string(bench.transcript("half")).unwrap();
    fs::write(bench.transcript("half"), whole.trim_end()).unwrap();
    assert_eq!(bench.hook(&half_written, &[ON]), "");
    assert_eq!(bench.searches(), Vec::<Value>::new());

    // Nothing was recorded for either, so the failure is searched for once it is all there.
    fs::write(bench.transcript("half"), whole).unwrap();
    assert!(bench.hook(&half_written, &[ON]).contains("linker.md"));
    assert!(bench
        .hook(&bench.input("behind", steps.len()), &[ON])
        .contains("linker.md"));
}

/// A server that does not answer costs the hook two seconds, once: the search is recorded
/// before it runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_server_costs_two_seconds_and_is_not_asked_again() {
    let bench = Bench::start(&json!([linker_note()])).await;
    let steps = failure("cargo build", 101, LINKER_OUTPUT);
    bench.delay_ms.store(60_000, Ordering::SeqCst);
    // The deadline of an ordinary request must not be what ends this one.
    let envs = [ON, ("OPENVIKING_TIMEOUT_MS", "25000")];
    let started = std::time::Instant::now();
    assert_eq!(bench.next_call("slow", &steps, &envs), "");
    let took = started.elapsed();
    assert_eq!(bench.searches().len(), 1);
    assert!(took < Duration::from_secs(12), "{took:?}");

    bench.delay_ms.store(0, Ordering::SeqCst);
    assert_eq!(bench.next_call("slow", &steps, &envs), "");
    assert_eq!(
        bench.searches().len(),
        1,
        "asked again for the same failure"
    );
}

/// A server that cannot answer gives no message, and no older search endpoint is tried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_search_injects_nothing_and_has_no_fallback() {
    let bench = Bench::start(&json!([linker_note()])).await;
    let steps = failure("cargo build", 101, LINKER_OUTPUT);
    let log = bench.temp.path().join("debug.log");
    let envs = [
        ON,
        ("OPENVIKING_DEBUG", "1"),
        ("OPENVIKING_DEBUG_LOG", log.to_str().unwrap()),
    ];
    let echo = "unexpected field in the search for `cargo build`";
    let error = json!({"status": "error", "error": {"code": "INVALID_ARGUMENT", "message": echo}});
    let replies = [
        (500, error.clone()),
        (404, json!({"detail": "Not Found"})),
        (400, error.clone()),
        (200, error),
        (200, json!("a page of the gateway")),
    ];
    for (n, reply) in replies.into_iter().enumerate() {
        *bench.reply.lock().unwrap() = reply;
        assert_eq!(bench.next_call(&format!("c-{n}"), &steps, &envs), "");
        // `searches` also checks that only the context search was asked.
        assert_eq!(bench.searches().len(), n + 1);
    }
    let log = fs::read_to_string(log).unwrap();
    assert_eq!(log.matches("error_recall_failed").count(), 5, "{log}");
    for private in ["cargo build", "linker"] {
        assert!(!log.contains(private), "{private:?} in {log}");
    }
}

/// Without a state to record the search in there is none, so a failure cannot be searched for
/// again and again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_search_while_the_state_cannot_be_written() {
    let bench = Bench::start(&json!([linker_note()])).await;
    let steps = failure("cargo build", 101, LINKER_OUTPUT);
    let locks = bench.paths.plugin_data.join("locks");
    fs::create_dir_all(&locks).unwrap();
    let held = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(locks.join("state-busy.lock"))
        .unwrap();
    held.lock().unwrap();
    assert_eq!(bench.next_call("busy", &steps, &[ON]), "");
    assert_eq!(bench.searches(), Vec::<Value>::new());
    drop(held);
    assert!(bench.next_call("busy", &steps, &[ON]).contains("linker.md"));
}

/// A note is kept when it shares two distinctive words with the query: whole words, not those
/// of every error message, and not the folders of an absolute path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_needs_two_distinctive_words_of_the_query() {
    let bench = Bench::start(&json!([
        note("one", "We ship the linker with the image."),
        note("one-twice", "linker linker LINKER"),
        note(
            "common",
            "Error: the build command failed, a file was not found in line 3."
        ),
        note("parts", "relinkers and cargoes"),
        note("folders", "Work happens in /home/alice/projects/other."),
        note("empty", ""),
        note("two", "Cargo needs a Linker: install build-essential."),
    ]))
    .await;
    let output =
        "error: linker `cc` not found\nerror: failed to read /home/alice/projects/demo/Cargo.toml";
    let message = bench.next_call("c", &failure("cargo build", 101, output), &[ON]);
    let kept: Vec<&str> = message
        .lines()
        .filter_map(|line| line.strip_prefix("- "))
        .collect();
    assert_eq!(kept, [note_uri("two")], "{message}");
}

/// At most three notes, and 2,400 characters of their text whatever the script.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_holds_three_notes_and_2400_characters_of_text() {
    let bench = Bench::start(&json!([])).await;
    let steps = failure("cargo build", 101, LINKER_OUTPUT);
    let notes_of = |message: &str| {
        message
            .split_once("they may not apply here:\n")
            .and_then(|(_, rest)| rest.strip_suffix("\n</openviking-context>"))
            .map(str::to_string)
    };

    let short: Vec<Value> = ["a", "b", "c", "d"]
        .iter()
        .map(|name| note(name, "cargo linker\nsecond line"))
        .collect();
    bench.answer(&json!(short));
    let expected: Vec<String> = ["a", "b", "c"]
        .iter()
        .map(|name| format!("- {}\n  cargo linker\n  second line", note_uri(name)))
        .collect();
    let message = bench.next_call("short", &steps, &[ON]);
    assert_eq!(notes_of(&message), Some(expected.join("\n")), "{message}");

    let long = |chars: usize| {
        let head = "cargo linker ";
        format!("{head}{}", "链".repeat(chars - head.chars().count()))
    };
    bench.answer(&json!([
        note("a", &long(1_500)),
        note("b", &long(1_500)),
        note("c", "cargo linker"),
    ]));
    let message = bench.next_call("long", &steps, &[ON]);
    let cut: String = long(1_500).chars().take(899).collect();
    let expected = format!(
        "- {}\n  {}\n- {}\n  {cut}…",
        note_uri("a"),
        long(1_500),
        note_uri("b")
    );
    assert_eq!(notes_of(&message), Some(expected));
}

/// The search leaves out what the turn already has: the configured URIs and the memories
/// recalled before. The recalled text can also name a folder, which would hide everything in
/// it, and URIs the server refuses the whole search for; those stay out of the request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recalled_memories_are_excluded_from_the_search() {
    let bench = Bench::start(&json!([])).await;
    let peer = "viking://user/alice/peers/example.com-demo/memories/experiences/peer.md";
    write_state(
        &bench.paths,
        "c",
        json!({"recall_turn": 0, "recalled_uris": [
            note_uri("known"),
            peer,
            "viking://~/memories/entities/tools/cc.md",
            "viking://~/memories",
            "viking://user/alice/memories/experiences",
            "viking://user/alice/memories/entities/tools",
            "viking://user/memories/experiences/old.md",
            "viking://user/skills",
            "viking://resources/docs/build.md",
        ]}),
    );
    let settings = [
        ON,
        (
            "OPENVIKING_RECALL_EXCLUDE_URIS",
            "viking://user/alice/memories/events",
        ),
    ];
    bench.next_call("c", &failure("cargo build", 101, LINKER_OUTPUT), &settings);
    assert_eq!(
        bench.searches()[0]["exclude_uris"],
        json!([
            "viking://user/alice/memories/events",
            note_uri("known"),
            peer,
            "viking://~/memories/entities/tools/cc.md",
        ])
    );
}

/// The source line after the answer counts the notes with the memories recalled for the prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_source_line_lists_the_injected_notes() {
    let bench = Bench::start(&json!([note("prompt", "Fix the build with make.")])).await;
    let view = ("OPENVIKING_USAGE_VIEW", "expanded");
    let steps = failure("cargo build", 101, LINKER_OUTPUT);
    let answered = |id: &str, first_step: u64| {
        let answer = json!({"step_index":first_step + 3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Fixed."});
        let mut file = OpenOptions::new()
            .append(true)
            .open(bench.transcript(id))
            .unwrap();
        file.write_all(format!("{answer}\n").as_bytes()).unwrap();
        let reply = bench.run("post-invocation", &bench.input(id, 4), &[view]);
        reply["injectSteps"][0]["systemMessage"]["metadata"]["user_markdown"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };

    write_transcript(&bench.transcript("both"), &steps[..1]);
    let mut first = bench.input("both", 1);
    first["invocationNum"] = json!(0);
    assert!(bench.hook(&first, &[ON]).contains("prompt.md"));
    bench.answer(&json!([linker_note()]));
    assert!(bench.next_call("both", &steps, &[ON]).contains("linker.md"));
    assert_eq!(
        answered("both", 0),
        format!(
            "OpenViking · 2 sources · 2 memories\n- `{}` · auto-recalled\n- `{}` · auto-recalled",
            note_uri("linker"),
            note_uri("prompt")
        )
    );

    // What an earlier turn recalled does not belong to this one.
    write_state(
        &bench.paths,
        "later",
        json!({"recall_turn": 4, "recalled_uris": [note_uri("prompt")]}),
    );
    let steps = [
        prompt(9),
        runs(10, &["cargo build"]),
        exited(11, 101, LINKER_OUTPUT),
    ];
    write_transcript(&bench.transcript("later"), &steps);
    let input = bench.input("later", 12);
    assert!(bench.hook(&input, &[ON]).contains("linker.md"));
    assert_eq!(
        answered("later", 9),
        format!(
            "OpenViking · 1 source · 1 memory\n- `{}` · auto-recalled",
            note_uri("linker")
        )
    );
}

/// With `redactSecrets` on, a password leaves neither with the command nor with the output that
/// repeats it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn credentials_stay_out_of_the_query() {
    let bench = Bench::start(&json!([])).await;
    let secret = "Gr33n-Tiger-42";
    let query = |id: &str, command: &str, output: &str, extra: &[(&str, &str)]| {
        let steps = failure(command, 1, output);
        bench.next_call(id, &steps, &[&[ON], extra].concat());
        let searches = bench.searches();
        searches.last().unwrap()["query"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let on = [("OPENVIKING_REDACT_SECRETS", "1")];

    let command = format!("mysql -uroot -p{secret} shop");
    let output = format!("ERROR 1045: Access denied for root\nfatal: {secret} was rejected");
    let raw = query("raw", &command, &output, &[]);
    assert_eq!(raw, format!("{command}\n{output}"), "off by default");
    assert_eq!(
        query("clean", &command, &output, &on),
        "mysql -uroot -p[REDACTED] shop\nERROR 1045: Access denied for root\n\
         fatal: [REDACTED:password] was rejected"
    );

    // Neither the command nor its output says what it is, but the user has.
    let command = format!("./deploy.sh {secret}");
    let mut steps = failure(&command, 1, &format!("error: {secret} was rejected"));
    steps[0]["content"] = json!(format!("The root password is {secret}. Deploy the shop."));
    bench.next_call("said", &steps, &[ON, on[0]]);
    assert_eq!(
        bench.searches().last().unwrap()["query"],
        "./deploy.sh [REDACTED:password]\nerror: [REDACTED:password] was rejected"
    );

    // Only the output says that the argument is a password, and the cut at 300 characters goes
    // through the middle of it.
    let command = format!("deploy {} {secret}", "x".repeat(286));
    assert_eq!(command.find(secret), Some(294));
    let output = format!("error: password={secret} was rejected");
    let cut = query("cut", &command, &output, &on);
    assert!(!cut.contains(&secret[..4]), "{cut}");
    assert_eq!(cut.lines().next().unwrap().chars().count(), 300, "{cut}");
}

/// The status line tells how the recall of the prompt went. A search after a failed command says
/// nothing about that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_status_line_keeps_the_count_of_the_prompt() {
    let bench = Bench::start(&json!([
        note("one", "Fix the build with make."),
        note("two", "The build needs cmake.")
    ]))
    .await;
    let line = |id: &str| {
        let envs = worker_envs(bench.temp.path(), &bench.paths);
        let envs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (&**k, &**v)).collect();
        let input = json!({"conversation_id": id, "cwd": bench.temp.path()}).to_string();
        run_hook_cmd(&["statusline"], &input, &envs).stdout
    };
    let steps = failure("cargo build", 101, LINKER_OUTPUT);
    write_transcript(&bench.transcript("c"), &steps[..1]);
    let mut first = bench.input("c", 1);
    first["invocationNum"] = json!(0);
    assert!(bench.hook(&first, &[ON]).contains("one.md"));
    let recalled = line("c");
    assert!(recalled.contains("recall 2 memories"), "{recalled}");

    bench.answer(&json!([linker_note()]));
    assert!(bench.next_call("c", &steps, &[ON]).contains("linker.md"));
    assert_eq!(line("c"), recalled);
}

/// After a compaction, the startup block and the notes come in one message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joins_the_block_of_a_compaction() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    let transcript = temp.path().join("transcript.jsonl");
    let mut steps = failure("cargo build", 101, LINKER_OUTPUT);
    steps.push(json!({"step_index":3,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","content":"summary"}));
    write_transcript(&transcript, &steps);
    let mut envs = worker_envs(temp.path(), &paths);
    envs.push((ON.0.to_string(), ON.1.to_string()));
    envs.push(("OPENVIKING_AUTO_CAPTURE".to_string(), "0".to_string()));
    let refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let input = json!({"conversationId": "c", "cwd": temp.path(), "transcriptPath": transcript,
        "invocationNum": 4, "initialNumSteps": 4, "lastUserInput": "Fix the build"});
    let out = run_hook_cmd(&["hook", "pre-invocation"], &input.to_string(), &refs);
    let message = injected(&serde_json::from_str(&out.stdout).unwrap());
    let compaction = message.find("<openviking-context source=\"compaction\">");
    let notes = message.find("<openviking-context source=\"command-error\">");
    assert!(compaction.is_some(), "{message}");
    assert!(notes > compaction, "{message}");
    assert_eq!(mock.search_hits.load(Ordering::SeqCst), 1);
}

#[test]
fn status_and_doctor_show_the_switch() {
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), "http://127.0.0.1:9", "key");
    let show = |args: &[&str], on: bool| {
        let mut envs = worker_envs(temp.path(), &paths);
        if on {
            envs.push((ON.0.to_string(), ON.1.to_string()));
        }
        run_with(args, &envs).stdout
    };
    for (command, off) in [("status", "off"), ("doctor", "OFF")] {
        for (on, word) in [(false, off), (true, "on")] {
            let text = show(&[command, "--offline"], on);
            let expected = format!("failed-command recall {word}");
            assert!(text.contains(&expected), "{expected:?} missing from {text}");
            let report = show(&[command, "--offline", "--json"], on);
            let report: Value = serde_json::from_str(&report).unwrap();
            assert_eq!(report["recall_on_error"], on, "{command}");
        }
    }
}
