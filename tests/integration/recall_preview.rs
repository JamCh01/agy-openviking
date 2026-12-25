//! `ov-agy recall` runs the recall of a message by hand. It must send what the hook sends, show what
//! the hook injects, and leave no trace.

use super::redact_preview::snapshot;
use super::*;

const QUESTION: &str = "cargo linker error on Alpine";

const LINKER: &str = "viking://user/alice/memories/experiences/alpine_linker.md";
const CARGO: &str = "viking://user/alice/memories/preferences/cargo.md";
const CI: &str = "viking://user/alice/peers/github.com-acme-blog/memories/entities/ci.md";
const MUSL: &str = "viking://user/alice/skills/musl";

/// The settings of every run, unless a test has others. The deadline leaves a busy machine time.
const SETTINGS: [(&str, &str); 2] = [
    ("OPENVIKING_PEER_ID", "github.com-acme-shop"),
    ("OPENVIKING_RECALL_CONTEXT_TIMEOUT_MS", "20000"),
];
/// How the output describes them.
const DESCRIBED: &str = "peer github.com-acme-shop, all peers, threshold 0.35, deadline 20.0 s";

const REDACT: (&str, &str) = ("OPENVIKING_REDACT_SECRETS", "1");
const NO_PEER: [(&str, &str); 2] = [
    ("OPENVIKING_PEER_ID", ""),
    ("OPENVIKING_PEER_SOURCE", "none"),
];
/// Nobody listens there.
const UNREACHABLE: [(&str, &str); 2] = [
    ("OPENVIKING_CREDENTIAL_SOURCE", "env"),
    ("OPENVIKING_URL", "http://127.0.0.1:9"),
];

/// The note about an answer that is not from the context search.
const OLDER: &str = "the context search was not available, so an older endpoint answered";

/// One request to a search endpoint.
#[derive(Debug, Clone, PartialEq)]
struct Search {
    /// The last segment of the path.
    endpoint: String,
    peer: Option<String>,
    body: Value,
}

/// A server that records the search requests and answers them as the test says, and a temporary
/// home configured for it.
struct Bench {
    searches: Arc<Mutex<Vec<Search>>>,
    /// Status and body by endpoint, or by endpoint and `target_uri`. This server lacks an
    /// endpoint without an entry.
    replies: Arc<Mutex<HashMap<String, (u16, Value)>>>,
    delay_ms: Arc<AtomicUsize>,
    conversations: AtomicUsize,
    base_url: String,
    temp: TempDir,
    paths: TestConfigPaths,
    _server: SpawnedServer,
}

impl Bench {
    /// A server whose context search answers with `memories()`.
    async fn start() -> Self {
        let searches = Arc::new(Mutex::new(Vec::new()));
        let replies = Arc::new(Mutex::new(HashMap::<String, (u16, Value)>::new()));
        let delay_ms = Arc::new(AtomicUsize::new(0));
        let handler = {
            let (searches, replies, delay_ms) = (
                Arc::clone(&searches),
                Arc::clone(&replies),
                Arc::clone(&delay_ms),
            );
            move |AxumPath(endpoint): AxumPath<String>,
                  headers: HeaderMap,
                  Json(body): Json<Value>| {
                let target = body["target_uri"].as_str().unwrap_or_default();
                let replies = replies.lock().unwrap();
                let reply = replies.get(&format!("{endpoint} {target}"));
                let reply = reply.or_else(|| replies.get(&endpoint)).cloned();
                let (status, reply) = reply.unwrap_or_else(|| (404, error("NOT_FOUND", "gone")));
                let peer = headers.get("x-openviking-actor-peer");
                searches.lock().unwrap().push(Search {
                    endpoint,
                    peer: peer.map(|peer| peer.to_str().unwrap().to_string()),
                    body,
                });
                let delay = delay_ms.load(Ordering::SeqCst) as u64;
                async move {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    (StatusCode::from_u16(status).unwrap(), Json(reply))
                }
            }
        };
        let extra = Router::new().route("/notes/api/v1/search/{endpoint}", post(handler));
        let server = spawn_mock_ov_server_with(Arc::default(), extra).await;
        let temp = TempDir::new().unwrap();
        let base_url = format!("http://{}/notes", server.addr);
        let paths = setup_test_ovcli(temp.path(), &base_url, "user-key-0123");
        let bench = Self {
            searches,
            replies,
            delay_ms,
            conversations: AtomicUsize::new(0),
            base_url,
            temp,
            paths,
            _server: server,
        };
        bench.answer("search", &memories());
        bench
    }

    /// The result `endpoint` answers with from here on.
    fn answer(&self, endpoint: &str, result: &Value) {
        self.reply(endpoint, 200, json!({"status": "ok", "result": result}));
    }

    fn reply(&self, endpoint: &str, status: u16, body: Value) {
        let mut replies = self.replies.lock().unwrap();
        replies.insert(endpoint.to_string(), (status, body));
    }

    /// The searches since the last call.
    fn searches(&self) -> Vec<Search> {
        std::mem::take(&mut self.searches.lock().unwrap())
    }

    /// The endpoints of the searches since the last call.
    fn asked(&self) -> Vec<String> {
        let searches = self.searches().into_iter();
        searches.map(|search| search.endpoint).collect()
    }

    fn run(&self, args: &[&str], stdin: &str, extra: &[(&str, &str)]) -> CommandOutput {
        let envs = worker_envs(self.temp.path(), &self.paths);
        let mut refs: Vec<(&str, &str)> =
            envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        refs.extend(SETTINGS);
        refs.extend_from_slice(extra);
        run_hook_cmd(args, stdin, &refs)
    }

    /// Runs `ov-agy recall` with `args` in the directory the hook runs in.
    fn recall(&self, args: &[&str], extra: &[(&str, &str)]) -> CommandOutput {
        let cwd = self.temp.path().display().to_string();
        self.run(&[&["recall", "--cwd", &cwd], args].concat(), "", extra)
    }

    /// Its text, when nothing goes wrong.
    fn text(&self, args: &[&str], extra: &[(&str, &str)]) -> String {
        let out = self.recall(args, extra);
        assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""), "{out:?}");
        out.stdout
    }

    /// The object `--json` prints, and the exit code.
    fn json(&self, args: &[&str], extra: &[(&str, &str)]) -> (Value, i32) {
        let out = self.recall(&[&["--json"], args].concat(), extra);
        assert_eq!(out.stderr, "");
        let report = serde_json::from_str(&out.stdout);
        let report = report.unwrap_or_else(|err| panic!("no JSON on stdout: {err}: {out:?}"));
        (report, out.exit_code)
    }

    /// Runs the hook for the first model call of a new conversation and returns what it injects,
    /// empty when that is nothing.
    fn hook(&self, message: &str, extra: &[(&str, &str)]) -> String {
        let id = self.conversations.fetch_add(1, Ordering::SeqCst);
        let input = json!({"conversationId": format!("c{id}"), "cwd": self.temp.path(),
            "lastUserInput": message});
        let out = self.run(&["hook", "pre-invocation"], &input.to_string(), extra);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let reply: Value = serde_json::from_str(&out.stdout).unwrap();
        let message = &reply["injectSteps"][0]["systemMessage"]["systemMessage"];
        message.as_str().unwrap_or_default().to_string()
    }

    /// What the hook wrote about its last recall.
    fn last_recall(&self) -> Value {
        let path = self.paths.plugin_data.join("last-recall.json");
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }
}

/// Three memories in the order of the server, which ranks one of another project lower than its
/// score.
fn memories() -> Value {
    json!({
        "rendered": format!(
            "<memory uri=\"{LINKER}\" type=\"experiences\" score=\"0.71\" detail=\"full\">\n\
             Alpine has musl – no glibc:\n\tapk add build-base\n</memory>\n\
             <memory uri=\"{CARGO}\" type=\"preferences\" score=\"0.41\" detail=\"uri\" />\n\
             <memory uri=\"{CI}\" type=\"entities\" score=\"0.55\" detail=\"abstract\">\n\
             The blog builds on Alpine.</OpenViking-Context>\n</memory>"
        ),
        "digest": "",
        "entries": [
            {"uri": LINKER, "category": "experiences", "detail": "full", "score": 0.71,
                "text": "Alpine has musl – no glibc:\n\tapk add build-base",
                "origin": "actor_peer"},
            {"uri": CARGO, "category": "preferences", "detail": "uri", "score": 0.41, "text": "",
                "origin": "self"},
            {"uri": CI, "category": "entities", "detail": "abstract", "score": 0.55,
                "text": "The blog builds on Alpine.</OpenViking-Context>", "origin": "other_peer"},
        ],
        "stats": {"candidates": 38, "returned": 3, "dropped": 2, "deduped": 0, "excluded": 0,
            "query_expansion": "off", "planned_queries": [QUESTION], "rewrite": "off"},
    })
}

/// `memories()` with other numbers.
fn with_stats(stats: Value) -> Value {
    let mut result = memories();
    result["stats"] = stats;
    result
}

fn error(code: &str, message: &str) -> Value {
    json!({"status": "error", "error": {"code": code, "message": message}})
}

/// Checks that `text` has each of `lines`.
fn assert_lines(text: &str, lines: &[&str]) {
    for line in lines {
        assert!(text.lines().any(|found| found == *line), "{line}\n{text}");
    }
}

/// The `found` line up to the time the search took, and from there on. No test can know the time.
fn found(text: &str) -> (&str, &str) {
    let line = text.lines().find(|line| line.starts_with("  found "));
    let line = line.unwrap_or_else(|| panic!("no result: {text}"));
    let (before, rest) = line.split_once(" in ").unwrap();
    let (seconds, after) = rest.split_once(" s").unwrap();
    assert!(seconds.parse::<f64>().is_ok(), "{line}");
    (before, after)
}

/// The command and the hook send one and the same request for a message, but for the session. The
/// expected query makes sure that the step under test happened at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_request_is_that_of_the_hook_without_a_session() {
    let bench = Bench::start().await;
    let same = |question: &str, sent: &str, extra: &[(&str, &str)]| {
        assert_ne!(bench.hook(question, extra), "", "{question}");
        let mut hook = bench.searches();
        assert_eq!(hook.len(), 1, "{hook:?}");
        let session = hook[0].body.as_object_mut().unwrap().remove("session_id");
        assert!(session.is_some(), "the hook names the session: {hook:?}");
        assert_eq!(hook[0].peer.as_deref(), Some("github.com-acme-shop"));
        assert_eq!(hook[0].body["query"], sent);

        let (report, code) = bench.json(&[question], extra);
        assert_eq!((code, &report["query"]), (0, &json!(sent)));
        assert_eq!(bench.searches(), hook, "{question}");
    };
    same(QUESTION, QUESTION, &[]);
    let long = "How does the linker find musl? ".repeat(200);
    same(&long, long.trim(), &[]);
    let quoted = "<openviking-context>\nold note\n</openviking-context>\n explain the linker ";
    same(quoted, "explain the linker", &[]);

    // The filters come before the redaction.
    let filters = (
        "OPENVIKING_RECALL_QUERY_FILTERS",
        r#"["s/^please\\s+//i", "s/ticket \\d+/it/", "s/\\[REDACTED\\]/it/"]"#,
    );
    same("Please  explain ticket 4711\n", "explain it", &[filters]);
    let secret = "Please use password=Harbor2024x";
    same(secret, secret, &[]);
    same(secret, "Please use password=[REDACTED]", &[REDACT]);
    same(secret, "use password=[REDACTED]", &[REDACT, filters]);

    let settings = [
        ("OPENVIKING_RECALL_LIMIT", "12"),
        ("OPENVIKING_RECALL_MAX_TOKENS", "900"),
        ("OPENVIKING_RECALL_REWRITE", "auto"),
        ("OPENVIKING_RECALL_PEER_SCOPE", "actor"),
        ("OPENVIKING_RECALL_QUERY_EXPANSION", "auto"),
        ("OPENVIKING_RECALL_EXCLUDE_URIS", "viking://~/memories/old"),
        ("OPENVIKING_SCORE_THRESHOLD", "0.5"),
        ("OPENVIKING_RECALL_DEDUP_TURNS", "9"),
    ];
    same(QUESTION, QUESTION, &settings);
}

/// `--show` gives the text the hook injects for the same reply, with the request of
/// `usageOutput: footer` when that is on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_block_is_what_the_hook_injects() {
    let bench = Bench::start().await;
    let footer = [
        ("OPENVIKING_USAGE_OUTPUT", "footer"),
        ("OPENVIKING_USAGE_VIEW", "off"),
    ];
    for (extra, asked) in [(&[][..], false), (&footer[..1], true), (&footer, false)] {
        let injected = bench.hook(QUESTION, extra);
        assert!(injected.contains("\n\tapk add build-base\n"), "{injected}");
        assert_eq!(injected.contains("<openviking-usage>"), asked, "{extra:?}");

        let (report, _) = bench.json(&["--show", QUESTION], extra);
        assert_eq!(report["block"], injected);
        assert_eq!(report["injected_chars"], injected.chars().count());
        let (report, _) = bench.json(&[QUESTION], extra);
        assert_eq!(report["block"], Value::Null, "only with --show");
        assert_eq!(report["injected_chars"], injected.chars().count());

        // A terminal gets the tab as spaces, because no control character goes there.
        let text = bench.text(&["--show", QUESTION], extra);
        let (_, block) = text
            .split_once("\n  block      what the hook would inject\n")
            .unwrap();
        assert_eq!(block, injected.replace('\t', "    ") + "\n");
        assert!(!bench.text(&[QUESTION], extra).contains("build-base"));
    }
}

/// A message the hook does not search for is not searched for here either, and the command says
/// why. Neither sends a request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_without_a_search_is_explained() {
    let bench = Bench::start().await;
    let skipped = |question: &str, extra: &[(&str, &str)], skipped: &str, reason: &str| {
        let (report, code) = bench.json(&["--show", question], extra);
        assert_eq!((code, &report["skipped"]), (0, &json!(skipped)), "{report}");
        assert_eq!(
            bench.text(&[question], extra),
            format!("  skipped    {reason}, so the hook does not search\n")
        );
        assert_eq!(bench.asked(), [""; 0], "the command searched: {question}");
        let injected = bench.hook(question, extra);
        assert!(!injected.contains("viking://"), "{injected}");
        assert_eq!(bench.asked(), [""; 0], "the hook searched: {question}");
    };
    let nomem = "the message has the private marker #nomem";
    skipped("#nomem why no linker", &[], "private", nomem);
    let marker = [("OPENVIKING_PRIVATE_MARKER", "/secret")];
    let reason = "the message has the private marker /secret";
    skipped("/secret why no linker", &marker, "private", reason);

    // The marker comes before the filters.
    let filters = [(
        "OPENVIKING_RECALL_QUERY_FILTERS",
        r#"["d/^standup/i", "s/ticket \\d+//"]"#,
    )];
    skipped("standup #nomem", &filters, "private", nomem);
    let dropped = "recallQueryFilters drops the message";
    skipped("Standup: what is new?", &filters, "filtered", dropped);
    let command = "the message is only a slash command";
    skipped(" /compact ", &[], "command", command);

    let short =
        |left: &str, least: u8| format!("{left} to search for, and minQueryLength is {least}");
    skipped("ok", &[], "short", &short("2 characters", 3));
    skipped("ticket 4711 x", &filters, "short", &short("1 character", 3));
    let only_quoted = "<openviking-context>\nold note\n</openviking-context>";
    skipped(only_quoted, &[], "short", &short("0 characters", 3));
    let least = [("OPENVIKING_MIN_QUERY_LENGTH", "40")];
    skipped(QUESTION, &least, "short", &short("28 characters", 40));
}

/// The hook keeps the turn of such a message in the state, so that a later call does not look at it
/// again, and the debug log says what the filters left of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hook_records_a_message_it_does_not_search_for() {
    let bench = Bench::start().await;
    let log = bench.temp.path().join("debug.jsonl");
    let extra = [
        ("OPENVIKING_RECALL_QUERY_FILTERS", r#"["d/^standup/i"]"#),
        ("OPENVIKING_DEBUG", "1"),
        ("OPENVIKING_DEBUG_LOG", log.to_str().unwrap()),
    ];
    for (id, (message, detail)) in [
        (
            "Standup",
            json!({"dropped": true, "len": 0, "command": false}),
        ),
        (
            "/compact",
            json!({"dropped": false, "len": 8, "command": true}),
        ),
        ("né", json!({"dropped": false, "len": 3, "command": false})),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(bench.hook(message, &extra), "");
        let text = fs::read_to_string(&log).unwrap();
        let entry: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(entry["stage"], "query_filtered_or_short", "{entry}");
        assert_eq!(entry["detail"], detail, "{entry}");
        let state = bench.paths.plugin_data.join(format!("state/c{id}.json"));
        let state: Value = serde_json::from_slice(&fs::read(state).unwrap()).unwrap();
        assert!(state["last_recall_hash"].is_string(), "{state}");
        assert_eq!(state["peer_id"], "github.com-acme-shop");
    }
}

/// While recall is off, the command says so for every switch that does it, and still searches.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recall_that_is_off_is_noted_and_tried_all_the_same() {
    let bench = Bench::start().await;
    let off = |switch: &str, value: &str, reason: &str| {
        let extra = [(switch, value)];
        assert_eq!(bench.hook(QUESTION, &extra), "", "{reason}");
        assert_eq!(bench.asked(), [""; 0], "{reason}");

        let note = format!("{reason}, so the hook does not search");
        let (report, code) = bench.json(&[QUESTION], &extra);
        assert_eq!((code, &report["notes"]), (0, &json!([note])));
        assert_eq!(report["hits"].as_array().unwrap().len(), 3);
        assert_eq!(bench.asked(), ["search"]);
        let text = bench.text(&[QUESTION], &extra);
        assert_lines(&text, &[&format!("  note       {note}")]);
        assert_eq!(found(&text).0, "  found      3 of 38 candidates");
        assert_eq!(bench.asked(), ["search"]);
    };
    off("OPENVIKING_AUTO_RECALL", "0", "autoRecall is off");
    let reason = "the plugin is off (env:OPENVIKING_MEMORY_ENABLED=false)";
    off("OPENVIKING_MEMORY_ENABLED", "0", reason);
    off("OPENVIKING_BYPASS_SESSION", "1", "bypassSession is on");
    let this = bench.temp.path().display().to_string();
    let matches = "bypassSessionPatterns matches this directory";
    off("OPENVIKING_BYPASS_SESSION_PATTERNS", &this, matches);

    let (report, _) = bench.json(&[QUESTION], &[]);
    assert_eq!(report["notes"], json!([]), "recall is on");
}

/// The settings are those the hook has in the directory of `--cwd`, or in the current one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_settings_are_those_of_the_directory() {
    let bench = Bench::start().await;
    let shop = bench.temp.path().join("shop");
    fs::create_dir_all(shop.join(".openviking")).unwrap();
    let settings = json!({"peer": {"id": "shop"},
        "recall": {"enabled": false, "score_threshold": 0.6}});
    fs::write(shop.join(".openviking/config.json"), settings.to_string()).unwrap();
    let ask = |cwd: &Path| {
        let args = ["recall", "--json", "--cwd", cwd.to_str().unwrap(), QUESTION];
        let out = bench.run(&args, "", &[("OPENVIKING_PEER_ID", "")]);
        let report: Value = serde_json::from_str(&out.stdout).unwrap();
        let search = bench.searches().remove(0);
        assert_eq!(report["peer"], json!(search.peer));
        let threshold = search.body["score_threshold"].as_f64();
        (search.peer, threshold, report["notes"].clone())
    };
    let off = json!(["autoRecall is off, so the hook does not search"]);
    assert_eq!(ask(&shop), (Some("shop".to_string()), Some(0.6), off));
    let (peer, threshold, notes) = ask(bench.temp.path());
    assert_ne!(peer.as_deref(), Some("shop"));
    assert_eq!((threshold, notes), (Some(0.35), json!([])));

    // agy names a workspace by its whole path, and the patterns are written for that.
    let here = std::env::current_dir().unwrap();
    let bypassed = |cwd: &[&str], pattern: &Path| {
        let patterns = json!([pattern]).to_string();
        let extra = [("OPENVIKING_BYPASS_SESSION_PATTERNS", patterns.as_str())];
        let out = bench.run(&[&["recall", QUESTION], cwd].concat(), "", &extra);
        assert_eq!(out.exit_code, 0, "{out:?}");
        out.stdout.contains("bypassSessionPatterns matches")
    };
    assert!(bypassed(&[], &here));
    assert!(bypassed(&["--cwd", "tests/"], &here.join("tests")));
    assert!(bypassed(&["--cwd", "src/../tests"], &here.join("tests")));
    assert!(!bypassed(&["--cwd", "src"], &here.join("tests")));
}

/// Nothing on this machine changes, whatever comes of the search, and no data directory appears.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_written() {
    let bench = Bench::start().await;
    let everything = || {
        let entries = fs::read_dir(bench.temp.path()).unwrap().count();
        (entries, snapshot(bench.temp.path()))
    };
    let run_all = || {
        let before = everything();
        bench.asked();
        assert_eq!(bench.recall(&["--show", QUESTION], &[]).exit_code, 0);
        assert_eq!(bench.recall(&["--json", QUESTION], &[]).exit_code, 0);
        assert_eq!(bench.asked(), ["search", "search"]);
        assert_eq!(bench.recall(&["#nomem a secret"], &[]).exit_code, 0);
        assert_eq!(bench.recall(&["ok"], &[]).exit_code, 0);
        assert_eq!(bench.recall(&[QUESTION], &UNREACHABLE).exit_code, 1);
        assert_eq!(bench.asked(), [""; 0]);
        let after = everything();
        let names = |files: &[(PathBuf, Vec<u8>)]| -> Vec<PathBuf> {
            files.iter().map(|(path, _)| path.clone()).collect()
        };
        assert_eq!(names(&after.1), names(&before.1));
        assert!(after == before, "a file or a directory changed");
    };
    // The hook leaves the state of a conversation, its lock and the record of its recall.
    assert_ne!(bench.hook(QUESTION, &[]), "");
    assert_eq!(bench.last_recall()["outcome"], "injected");
    run_all();

    fs::remove_dir_all(&bench.paths.plugin_data).unwrap();
    run_all();
    assert!(!bench.paths.plugin_data.exists());
}

/// One line per hit with the best score first, whatever the order of the server, and what the
/// server left out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hits_are_listed_with_their_score_and_origin() {
    let bench = Bench::start().await;
    let chars = bench.hook(QUESTION, &[]).chars().count();
    let text = bench.text(&[QUESTION], &[]);
    let to_inject = format!(", {chars} characters to inject");
    assert_eq!(
        found(&text),
        ("  found      3 of 38 candidates", to_inject.as_str())
    );
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        [&lines[..2], &lines[3..]].concat(),
        [
            "  query      cargo linker error on Alpine (28 characters)",
            &format!("  search     context search, {DESCRIBED}"),
            &format!("    0.71  experiences  {LINKER}   this project, full text"),
            &format!("    0.55  entities     {CI}   other project, abstract"),
            &format!("    0.41  preferences  {CARGO}   shared, address only"),
            "  left out   2 over the token budget",
        ]
    );

    // The settings the search went by, and each number of the server that explains something.
    let queries = [QUESTION, "musl linker", "apk build-base"];
    let stats = json!({"candidates": 7, "returned": 3, "dropped": 1, "deduped": 3, "excluded": 4,
        "query_expansion": "used", "planned_queries": queries});
    bench.answer("search", &with_stats(stats));
    let settings = [
        ("OPENVIKING_RECALL_PEER_SCOPE", "actor"),
        ("OPENVIKING_SCORE_THRESHOLD", "0.4"),
        ("OPENVIKING_RECALL_CONTEXT_TIMEOUT_MS", "12500"),
    ];
    let text = bench.text(&[QUESTION], &settings);
    assert_eq!(found(&text).0, "  found      3 of 7 candidates");
    assert_lines(
        &text,
        &[
            "  search     context search, peer github.com-acme-shop, no other peers, threshold \
             0.4, deadline 12.5 s",
            "  left out   1 over the token budget, 3 with the text of another hit, 4 by \
             recallExcludeUris",
            "  expansion  the server also searched for: musl linker; apk build-base",
        ],
    );
}

/// Another version of the server can say less about a hit, or say it in another way. Nothing is
/// made up for that, and the hook injects the hits all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_in_another_form_is_shown_as_far_as_it_goes() {
    let bench = Bench::start().await;
    let entries = json!([
        {"uri": CARGO, "text": "Use a workspace.", "score": "high", "origin": 7, "detail": {}},
        {"uri": LINKER, "score": 0.4},
    ]);
    // Numbers that are none, and a query that was planned but not searched for.
    let stats = json!({"candidates": "many", "dropped": -1, "query_expansion": "failed",
        "planned_queries": ["musl linker"]});
    bench.answer("search", &json!({"entries": entries, "stats": stats}));
    assert!(bench.hook(QUESTION, &[]).contains(CARGO));
    let text = bench.text(&[QUESTION], &NO_PEER);
    assert_eq!(found(&text).0, "  found      2 hits");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        [&lines[1..2], &lines[3..]].concat(),
        [
            "  search     context search, no peer, all peers, threshold 0.35, deadline 20.0 s",
            &format!("    0.40  {LINKER}"),
            &format!("       -  {CARGO}"),
        ]
    );
    let (report, _) = bench.json(&[QUESTION], &[]);
    let hit = |uri: &str, score: Value| {
        json!({"uri": uri, "category": null, "score": score, "origin": null, "detail": null,
            "injected": true})
    };
    let hits = [hit(CARGO, Value::Null), hit(LINKER, json!(0.4))];
    assert_eq!((&report["hits"], &report["stats"]), (&json!(hits), &stats));

    // Hits that the server did not put together are ranked as the hook lists them.
    let memory = json!({"uri": CARGO, "context_type": "memory", "score": 0.5});
    let skill = json!({"uri": MUSL, "context_type": "skill", "category": "tools", "score": 0.8});
    bench.answer("search", &json!({"memories": [memory], "skills": [skill]}));
    let (report, _) = bench.json(&["--show", QUESTION], &[]);
    assert_eq!(report["block"], bench.hook(QUESTION, &[]));
    assert_eq!(
        (&report["via"], &report["notes"]),
        (&json!("context"), &json!([]))
    );
    let hits = report["hits"].as_array().unwrap().iter();
    let hits: Vec<_> = hits
        .map(|hit| (&hit["uri"], &hit["category"], &hit["injected"]))
        .collect();
    assert_eq!(
        json!(hits),
        json!([[MUSL, "tools", true], [CARGO, "memory", true]])
    );

    bench.answer("search", &json!({"rendered": "a note without a list"}));
    let text = bench.text(&[QUESTION], &[]);
    assert_eq!(found(&text).0, "  found      a text without a list of hits");
    assert_eq!(text.lines().count(), 3, "{text}");
}

/// What the server condensed or left out is not shown as injected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hit_that_is_not_injected_says_so() {
    let bench = Bench::start().await;
    let injected = |report: &Value| -> Vec<Value> {
        let hits = report["hits"].as_array().unwrap().iter();
        hits.map(|hit| hit["injected"].clone()).collect()
    };
    let (report, _) = bench.json(&[QUESTION], &[]);
    assert_eq!(injected(&report), [true, true, true]);

    // A digest names one of the hits, and a longer address that starts like another one.
    let mut result = with_stats(json!({"rewrite": "ok"}));
    let digest = format!("Digest:\n- Alpine needs build-base ({LINKER}).\n- See {CARGO}.bak");
    result["digest"] = json!(digest);
    bench.answer("search", &result);
    let (report, _) = bench.json(&["--show", QUESTION], &[]);
    assert!(report["block"].as_str().unwrap().contains(&digest));
    assert_eq!(injected(&report), [true, false, false]);
    assert_eq!(report["hits"][0]["detail"], "full", "as the server said it");
    let text = bench.text(&[QUESTION], &[]);
    let (before, after) = found(&text);
    assert_eq!(before, "  found      3 hits");
    assert!(after.ends_with(" characters to inject, condensed by the server"));
    assert_lines(
        &text,
        &[
            &format!("    0.71  experiences  {LINKER}   this project"),
            &format!("    0.55  entities     {CI}   other project, not injected"),
            &format!("    0.41  preferences  {CARGO}   shared, not injected"),
        ],
    );

    // The model of the server read them and found none that helps.
    bench.answer("search", &with_stats(json!({"rewrite": "no_relevant"})));
    assert_eq!(bench.hook(QUESTION, &[]), "");
    let (report, code) = bench.json(&["--show", QUESTION], &[]);
    assert_eq!(injected(&report), [false, false, false]);
    assert_eq!((code, &report["block"]), (0, &Value::Null));
    assert_eq!(report["injected_chars"], 0);
    let text = bench.text(&["--show", QUESTION], &[]);
    let nothing = ", nothing to inject: the server's rewrite found nothing relevant";
    assert_eq!(found(&text), ("  found      3 hits", nothing));
    assert_lines(
        &text,
        &[&format!("    0.71  experiences  {LINKER}   this project")],
    );
    assert!(!text.contains("  block"), "{text}");
}

/// Nothing found is a result too. The threshold is what the user can change about it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_search_without_hits_names_the_threshold() {
    let bench = Bench::start().await;
    let extra = [("OPENVIKING_SCORE_THRESHOLD", "0.62")];
    let nothing = |stats: Value, before: &str, lines: usize| {
        let result = json!({"rendered": "", "entries": [], "stats": stats});
        bench.answer("search", &result);
        let text = bench.text(&["--show", QUESTION], &extra);
        assert_eq!(found(&text), (before, " (threshold 0.62)"));
        assert_eq!(text.lines().count(), lines, "{text}");
        let (report, code) = bench.json(&["--show", QUESTION], &extra);
        assert_eq!((code, &report["error"]), (0, &Value::Null));
        assert_eq!((&report["hits"], &report["stats"]), (&json!([]), &stats));
        assert_eq!(report["block"], Value::Null);
        text
    };
    nothing(json!({"candidates": 0}), "  found      nothing", 3);
    nothing(Value::Null, "  found      nothing", 3);
    let stats = json!({"candidates": 2, "dropped": 2});
    let text = nothing(stats, "  found      none of 2 candidates", 4);
    assert_lines(&text, &["  left out   2 over the token budget"]);
}

/// A server without the context search. The deprecated preset says less, and the output names it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_answer_of_the_deprecated_preset_is_shown() {
    let bench = Bench::start().await;
    bench.replies.lock().unwrap().remove("search");
    let stats = json!({"candidates": 4, "deprecated": true});
    let entry = json!({"uri": LINKER, "type": "experiences", "score": 0.7, "summary": "apk add"});
    let rendered = format!("- {LINKER}: apk add build-base");
    let result = json!({"rendered": rendered, "entries": [entry], "stats": stats});
    bench.answer("recall", &result);
    let injected = bench.hook(QUESTION, &[]);
    assert!(injected.contains(&rendered), "{injected}");
    assert_eq!(bench.asked(), ["search", "recall"]);

    let (report, code) = bench.json(&["--show", QUESTION], &[]);
    assert_eq!((code, &report["via"]), (0, &json!("recall")));
    assert_eq!(bench.asked(), ["search", "recall"]);
    assert_eq!(report["block"], injected);
    assert_eq!(
        (&report["notes"], &report["stats"]),
        (&json!([OLDER]), &stats)
    );
    assert_eq!(
        report["hits"],
        json!([{"uri": LINKER, "category": "experiences", "score": 0.7, "origin": null,
            "detail": null, "injected": true}])
    );
    let text = bench.text(&[QUESTION], &[]);
    assert_eq!(found(&text).0, "  found      1 of 4 candidates");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        [&lines[1..3], &lines[4..]].concat(),
        [
            &format!("  note       {OLDER}"),
            &format!("  search     /api/v1/search/recall, {DESCRIBED}"),
            &format!("    0.70  experiences  {LINKER}"),
        ]
    );
}

/// `find` is what a server has left that knows neither. It is asked for memories and for skills.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_answer_of_find_is_shown() {
    let bench = Bench::start().await;
    bench.replies.lock().unwrap().remove("search");
    let memory = json!({"uri": CARGO, "context_type": "memory", "category": "", "score": 0.5,
        "abstract": "Use a workspace."});
    let skill = json!({"uri": MUSL, "context_type": "skill", "score": 0.8, "abstract": "musl"});
    bench.answer("find", &json!({"memories": [memory], "skills": [skill]}));
    let injected = bench.hook(QUESTION, &[]);
    assert!(injected.contains(MUSL), "{injected}");
    bench.asked();

    let (report, code) = bench.json(&["--show", QUESTION], &[]);
    assert_eq!((code, &report["via"]), (0, &json!("find")));
    assert_eq!(bench.asked(), ["search", "recall", "find", "find"]);
    assert_eq!(
        (&report["block"], &report["stats"]),
        (&json!(injected), &Value::Null)
    );
    let hit = |uri: &str, category: &str, score: f64| {
        json!({"uri": uri, "category": category, "score": score, "origin": null, "detail": null,
            "injected": true})
    };
    let hits = [hit(MUSL, "skill", 0.8), hit(CARGO, "memory", 0.5)];
    assert_eq!(report["hits"], json!(hits), "each address once");
    let text = bench.text(&[QUESTION], &[]);
    assert_eq!(found(&text).0, "  found      2 hits");
    let search = format!("  search     /api/v1/search/find, {DESCRIBED}");
    assert_lines(&text, &[&format!("  note       {OLDER}"), &search]);

    // Hits that do not fit into the text are on the list, but not as injected.
    let many = (0..40).map(|n| {
        let uri = format!(
            "viking://user/alice/memories/events/{n}/{}.md",
            "x".repeat(80)
        );
        json!({"uri": uri, "context_type": "memory", "score": 0.9, "abstract": "x".repeat(400)})
    });
    bench.answer("find", &json!({"memories": many.collect::<Vec<_>>()}));
    let settings = [
        ("OPENVIKING_RECALL_LIMIT", "40"),
        ("OPENVIKING_RECALL_MAX_TOKENS", "256"),
    ];
    let (report, _) = bench.json(&["--show", QUESTION], &settings);
    let block = report["block"].as_str().unwrap();
    let hits = report["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 40);
    assert_eq!(
        (&hits[0]["injected"], &hits[39]["injected"]),
        (&json!(true), &json!(false))
    );
    for hit in hits {
        assert_eq!(
            hit["injected"],
            block.contains(hit["uri"].as_str().unwrap())
        );
    }
}

/// The server answers although a part of the search failed. What is there is then not the whole
/// result, and nothing does not mean that there is nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_search_that_failed_in_part_says_so() {
    let bench = Bench::start().await;
    let errors = ["find: the index is locked", "skills: timed out"];
    let stats = json!({"candidates": 0, "retrieval_errors": errors});
    bench.answer("search", &json!({"entries": [], "stats": stats}));
    let note = "part of the search failed: find: the index is locked; skills: timed out";
    let (report, code) = bench.json(&[QUESTION], &[]);
    assert_eq!((code, &report["notes"]), (0, &json!([note])));
    let text = bench.text(&[QUESTION], &[]);
    assert_lines(&text, &[&format!("  note       {note}")]);

    // `find` is two searches, and one of them is enough for the hook.
    bench.reply("search", 503, error("UNAVAILABLE", "starting"));
    let memory = json!({"uri": CARGO, "context_type": "memory", "score": 0.5});
    bench.answer("find viking://~/memories", &json!({"memories": [memory]}));
    bench.reply("find viking://~/skills", 500, error("INTERNAL", "x"));
    assert!(bench.hook(QUESTION, &[]).contains(CARGO));
    let (report, code) = bench.json(&[QUESTION], &[]);
    assert_eq!((code, &report["via"]), (0, &json!("find")));
    assert_eq!(report["hits"][0]["uri"], CARGO);
    let note = report["notes"][1].as_str().unwrap();
    assert!(note.starts_with("part of the search failed: "), "{note}");
    assert!(note.contains("500"), "{note}");
}

/// The deadline is that of the hook for the same message, unless a recall timed out before, and an
/// answer that comes later is an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_deadline_is_that_of_the_hook() {
    let bench = Bench::start().await;
    let no_fixed = ("OPENVIKING_RECALL_CONTEXT_TIMEOUT_MS", "0");
    let same = |question: &str, extra: &[(&str, &str)], deadline: u64| {
        let extra = [&[no_fixed], extra].concat();
        let (report, _) = bench.json(&[question], &extra);
        assert_eq!(report["deadline_ms"], deadline);
        bench.hook(question, &extra);
        bench.last_recall()["deadline_ms"].as_u64().unwrap()
    };
    let short = ("OPENVIKING_RECALL_TIMEOUT_MS", "3800");
    let rewrite = ("OPENVIKING_RECALL_REWRITE", "server");
    for (question, extra, deadline) in [
        (QUESTION, &[][..], 15_000),
        (QUESTION, &[short], 3_800),
        (&"a".repeat(2_250), &[short], 9_400),
        (&"a".repeat(5_000), &[short], 15_000),
        (QUESTION, &[short, rewrite], 15_000),
    ] {
        assert_eq!(same(question, extra, deadline), deadline);
    }
    // After a recall that timed out, the hook waits less. No conversation waits for this one.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let mut last = bench.last_recall();
    last["timed_out_at_ms"] = json!(u64::try_from(now.unwrap().as_millis()).unwrap());
    let path = bench.paths.plugin_data.join("last-recall.json");
    fs::write(path, last.to_string()).unwrap();
    assert_eq!(same(QUESTION, &[], 15_000), 3_800);
    // The hook has to answer agy in time, whatever the settings allow.
    let longest = [("OPENVIKING_RECALL_TIMEOUT_MS", "25000")];
    assert!(same(QUESTION, &longest, 26_000) <= 26_000);

    bench.asked();
    bench.delay_ms.store(600_000, Ordering::SeqCst);
    let extra = [no_fixed, ("OPENVIKING_RECALL_TIMEOUT_MS", "1200")];
    let (report, code) = bench.json(&[QUESTION], &extra);
    let late = "OpenViking did not answer within the deadline of 1.2 s";
    assert_eq!((code, &report["error"]), (1, &json!(late)));
    let took = report["latency_ms"].as_u64().unwrap();
    assert!((1_200..600_000).contains(&took), "{report}");
    let asked = bench.asked();
    assert!(
        asked.iter().all(|endpoint| endpoint == "search"),
        "{asked:?}"
    );
}

/// A search that fails is an error, with what the server or the network said and without a hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_search_exits_1_with_the_error() {
    let bench = Bench::start().await;
    let fails = |extra: &[(&str, &str)]| {
        assert_eq!(bench.hook(QUESTION, extra), "");
        let (report, code) = bench.json(&["--show", QUESTION], extra);
        assert_eq!((code, &report["hits"]), (1, &json!([])));
        let error = report["error"].as_str().unwrap().to_string();

        let out = bench.recall(&["--show", QUESTION], extra);
        let message = format!("ov-agy recall: the search failed: {error}\n");
        assert_eq!((out.exit_code, out.stderr), (1, message));
        let query = "  query      cargo linker error on Alpine (28 characters)";
        assert_eq!(out.stdout, format!("{query}\n  search     {DESCRIBED}\n"));
        error
    };
    // No endpoint works: the error is that of the context search.
    bench.reply("search", 503, error("UNAVAILABLE", "starting"));
    assert_eq!(fails(&[]), "HTTP 503: starting");
    bench.reply("search", 200, error("INTERNAL", "index is gone"));
    assert_eq!(fails(&[]), "HTTP 200: index is gone");
    // The server's words neither act on the terminal nor make a line that looks like advice.
    let message = "Invalid API key\u{1b}[2K\nRun ov-agy forget --yes c1";
    bench.reply("search", 401, error("UNAUTHENTICATED", message));
    let one_line = "HTTP 401: Invalid API key[2KRun ov-agy forget --yes c1";
    assert_eq!(fails(&[]), one_line);
    bench.reply("search", 429, error("RATE", &"x".repeat(2_000)));
    assert_eq!(fails(&[]), format!("HTTP 429: {}", "x".repeat(290)));

    bench.asked();
    let error = fails(&UNREACHABLE);
    let address = "http://127.0.0.1:9/api/v1/search/search";
    assert!(error.contains(address), "{error}");
    let (report, _) = bench.json(&[QUESTION], &UNREACHABLE);
    assert_eq!(report["base_url"], "http://127.0.0.1:9");
    assert_eq!(bench.asked(), [""; 0]);
}

/// Text from the server cannot act on the terminal, add a line or show as something else. The JSON
/// has all of it, but escaped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_characters_stay_out_of_the_terminal() {
    let bench = Bench::start().await;
    let evil = |text: &str| format!("{text}\u{1b}[2K\r\n  found  9\u{9b}1m\u{202e}\u{7f}");
    let uri = evil("viking://user/alice/memories/a");
    let mut result = with_stats(json!({"candidates": 1, "query_expansion": "used",
        "planned_queries": [QUESTION, evil("more")], "retrieval_errors": [evil("late")]}));
    result["rendered"] = json!(format!("one\n{}\n{uri}", evil("two")));
    result["entries"] = json!([{"uri": uri, "category": evil("events"), "detail": evil("deep"),
        "origin": evil("team"), "score": 0.5}]);
    bench.answer("search", &result);
    let acts = |c: char| c.is_control() && c != '\n' || c == '\u{202e}';

    let text = bench.text(&["--show", QUESTION], &[]);
    assert!(!text.contains(acts), "{text:?}");
    let evil = |text: &str| format!("{text}[2K  found  91m");
    let (category, address) = (evil("events"), evil("viking://user/alice/memories/a"));
    let facts = format!("{}, {}", evil("team"), evil("deep"));
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        [&lines[1..2], &lines[4..7], &lines[9..11]].concat(),
        [
            "  note       part of the search failed: late[2K found 91m",
            &format!("    0.50  {category}  {address}   {facts}"),
            &format!(
                "  expansion  the server also searched for: {}",
                evil("more")
            ),
            "  block      what the hook would inject",
            "one",
            "two[2K",
        ]
    );

    let out = bench.recall(&["--json", "--show", QUESTION], &[]);
    assert!(!out.stdout.contains(acts), "{:?}", out.stdout);
    let report: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(report["hits"][0]["uri"], uri);
    assert_eq!(report["hits"][0]["injected"], true);
    assert_eq!(report["block"], bench.hook(QUESTION, &[]));
    assert_eq!(report["stats"], result["stats"]);
}

/// Every key is always there, whether the search had hits, did not run or failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_json_has_every_key() {
    let bench = Bench::start().await;
    let json = |args: &[&str], extra: &[(&str, &str)]| {
        let (mut report, code) = bench.json(args, extra);
        // No test can know the time.
        let took = report["latency_ms"].take();
        (report, code, took.is_u64())
    };
    let chars = bench.hook(QUESTION, &[]).chars().count();
    let hits = json!({
        "query": QUESTION,
        "skipped": null,
        "notes": [],
        "base_url": bench.base_url,
        "peer": "github.com-acme-shop",
        "peer_scope": "all",
        "via": "context",
        "latency_ms": null,
        "deadline_ms": 20_000,
        "error": null,
        "hits": [
            {"uri": LINKER, "category": "experiences", "score": 0.71, "origin": "actor_peer",
                "detail": "full", "injected": true},
            {"uri": CARGO, "category": "preferences", "score": 0.41, "origin": "self",
                "detail": "uri", "injected": true},
            {"uri": CI, "category": "entities", "score": 0.55, "origin": "other_peer",
                "detail": "abstract", "injected": true},
        ],
        "stats": memories()["stats"],
        "injected_chars": chars,
        "block": null,
    });
    assert_eq!(json(&[QUESTION], &[]), (hits, 0, true));

    let mut skipped = json!({
        "query": null,
        "skipped": "short",
        "notes": [],
        "base_url": bench.base_url,
        "peer": null,
        "peer_scope": "all",
        "via": null,
        "latency_ms": null,
        "deadline_ms": null,
        "error": null,
        "hits": [],
        "stats": null,
        "injected_chars": 0,
        "block": null,
    });
    assert_eq!(
        json(&["--show", "ok"], &NO_PEER),
        (skipped.clone(), 0, false)
    );

    bench.reply("search", 403, error("PERMISSION_DENIED", "not your peer"));
    let failed = &mut skipped;
    failed["query"] = json!(QUESTION);
    failed["skipped"] = Value::Null;
    failed["peer"] = json!("github.com-acme-shop");
    failed["peer_scope"] = json!("actor");
    failed["deadline_ms"] = json!(20_000);
    failed["error"] = json!("HTTP 403: not your peer");
    let actor = [("OPENVIKING_RECALL_PEER_SCOPE", "actor")];
    assert_eq!(
        json(&["--show", QUESTION], &actor),
        (failed.clone(), 1, true)
    );
}

/// When something else is sent than was asked, the output says which setting did it. It does not
/// show what was taken out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_question_is_explained() {
    let bench = Bench::start().await;
    let filter = (
        "OPENVIKING_RECALL_QUERY_FILTERS",
        r#"["s/^Dear agent, //"]"#,
    );
    let changed = |extra: &[(&str, &str)], sent: &str, notes: &[&str]| {
        let question = "  Dear agent, why is password=Harbor2024x refused?\n";
        let (report, _) = bench.json(&[question], extra);
        assert_eq!(
            (&report["query"], &report["notes"]),
            (&json!(sent), &json!(notes))
        );
        let text = bench.text(&[question], extra);
        let count = sent.chars().count();
        assert_lines(
            &text,
            &[&format!("  query      {sent} ({count} characters)")],
        );
        for note in notes {
            assert_lines(&text, &[&format!("  note       {note}")]);
        }
        for part in ["Dear agent", "Harbor2024x"] {
            assert_eq!(text.contains(part), sent.contains(part), "{part}: {text}");
        }
    };
    let filtered = "recallQueryFilters changed the question";
    let redacted = "redactSecrets removed credentials from the question";
    // The space around it is not worth a note.
    changed(&[], "Dear agent, why is password=Harbor2024x refused?", &[]);
    changed(
        &[filter],
        "why is password=Harbor2024x refused?",
        &[filtered],
    );
    let sent = "Dear agent, why is password=[REDACTED] refused?";
    changed(&[REDACT], sent, &[redacted]);
    let sent = "why is password=[REDACTED] refused?";
    changed(&[REDACT, filter], sent, &[filtered, redacted]);

    // A long question takes one line, and its length says that this is not all of it.
    let long = "Why does\n\tthe linker fail? ".repeat(100);
    let text = bench.text(&[&long], &[]);
    let line = text.lines().next().unwrap();
    let start = "  query      Why does the linker fail? Why does the linker fail? ";
    assert!(line.starts_with(start), "{line}");
    let end = format!("… ({} characters)", long.trim().chars().count());
    assert!(line.ends_with(&end), "{line}");
    assert!(line.chars().count() < 250, "{line}");
    assert_eq!(bench.json(&[&long], &[]).0["query"], long.trim());
}

/// The question comes from stdin when it is not an argument. Without a question nothing is sent
/// and the exit code is that of a usage error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_question_can_come_from_stdin() {
    let bench = Bench::start().await;
    let largest = format!("{QUESTION}{}", " ".repeat((1 << 20) - QUESTION.len()));
    for stdin in [&format!("{QUESTION}\n"), &largest] {
        let out = bench.run(&["recall"], stdin, &[]);
        assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
        assert_eq!(bench.searches()[0].body["query"], QUESTION);
    }

    let unusable = |args: &[&str], stdin: &str, reason: &str| {
        let out = bench.run(&[&["recall"], args].concat(), stdin, &[]);
        assert_eq!((out.exit_code, out.stdout.as_str()), (2, ""), "{args:?}");
        assert_eq!(out.stderr, format!("ov-agy recall: {reason}\n"));
    };
    let empty = "the question is empty";
    unusable(&[], "", empty);
    unusable(&["--json"], " \n\t", empty);
    unusable(&[""], "", empty);
    unusable(&["--json", "  "], "", empty);
    let reason = "the question is larger than 1 MiB";
    unusable(&[], &format!("{largest} "), reason);

    let mut child = Command::new(ov_agy_bin())
        .arg("recall")
        .envs(worker_envs(bench.temp.path(), &bench.paths))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"caf\xe9 on Alpine").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert_eq!((out.status.code(), out.stdout.len()), (Some(2), 0));
    let message = String::from_utf8_lossy(&out.stderr);
    assert_eq!(message, "ov-agy recall: the question is not UTF-8\n");
    assert_eq!(bench.asked(), [""; 0]);
}
