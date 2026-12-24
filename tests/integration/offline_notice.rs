//! A new conversation starts with one line that only the user sees when memory does not work: the
//! server does not answer, refuses the key or answers with an error.

use super::private_turns::Plugin;
use super::*;

const NO_ANSWER: &str =
    "OpenViking: the server does not answer, so this conversation starts without memories.";
const REFUSED: &str =
    "OpenViking: the server refuses the API key (401), so this conversation starts without memories.";
const NO_KEY: &str =
    "OpenViking: the server asks for an API key (401), so this conversation starts without memories.";
const FORBIDDEN: &str =
    "OpenViking: the server refuses the API key (403), so this conversation starts without memories.";
const UNAVAILABLE: &str =
    "OpenViking: the server answers with an error (503), so this conversation starts without memories.";
const NOT_FOUND: &str =
    "OpenViking: the server answers with an error (404), so this conversation starts without memories.";
const KEPT: &str = "Messages are kept and sent later.";
const DOCTOR: &str = "Run /ov-doctor to find out why.";

const HEALTH: &str = "health";
const STATUS: &str = "api/v1/system/status";

// ── The server ─────────────────────────────────────────────────────────────

/// Status and body, or `None` to leave the request without an answer.
type Reply = Option<(u16, String)>;

/// A server that answers as the test says, and an installation of the plugin that uses it. It is
/// served under `/ov`, because the common mock has a `/health` of its own.
struct Bench {
    replies: Arc<Mutex<HashMap<&'static str, Reply>>>,
    url: String,
    plugin: Plugin,
    _server: SpawnedServer,
}

impl Bench {
    /// A healthy server that has a profile of the user and nothing else.
    async fn start() -> Self {
        let replies: Arc<Mutex<HashMap<&'static str, Reply>>> = Arc::default();
        let shared = Arc::clone(&replies);
        let answer = move |AxumPath(path): AxumPath<String>| {
            let reply = shared.lock().unwrap().get(path.as_str()).cloned();
            async move {
                match reply {
                    Some(Some((status, body))) => (StatusCode::from_u16(status).unwrap(), body),
                    Some(None) => std::future::pending().await,
                    None => (StatusCode::NOT_FOUND, String::new()),
                }
            }
        };
        let routes = Router::new().route("/ov/{*path}", get(answer));
        let server = spawn_mock_ov_server_with(Arc::default(), routes).await;
        let url = format!("http://{}/ov", server.addr);
        let bench = Self {
            replies,
            plugin: Plugin::new(&url),
            url,
            _server: server,
        };
        let health = json!({"status": "ok", "healthy": true, "version": "0.6.0"});
        bench.reply(HEALTH, 200, &health.to_string());
        for (path, result) in [
            (STATUS, json!({"initialized": true, "user": "alice"})),
            ("api/v1/content/read", json!("Prefers small commits.")),
        ] {
            let body = json!({"status": "ok", "result": result});
            bench.reply(path, 200, &body.to_string());
        }
        bench
    }

    /// Answers requests for `path` like this from here on.
    fn reply(&self, path: &'static str, status: u16, body: &str) {
        let reply = Some((status, body.to_string()));
        self.replies.lock().unwrap().insert(path, reply);
    }

    /// Answers requests for `path` with an error of `OpenViking`.
    fn fail(&self, path: &'static str, status: u16) {
        let error = json!({"code": "SOME_CODE", "message": "What the server says about it"});
        let body = json!({"status": "error", "error": error});
        self.reply(path, status, &body.to_string());
    }

    /// Leaves requests for `path` without an answer from here on.
    fn hang(&self, path: &'static str) {
        self.replies.lock().unwrap().insert(path, None);
    }

    fn session(&self, envs: &[(&str, &str)]) -> Value {
        start(&self.plugin, &json!({}), envs)
    }

    /// The text for the model from a healthy server, with `user` as the identity and `more` as
    /// the last line about the session.
    fn block(&self, user: &str, more: &str) -> String {
        let url = &self.url;
        format!(
            "<openviking-session>\nstatus: connected (url={url}, version=0.6.0, latency=ms)\n\
             identity: user={user}, peer=none\nsession_id: agy-c\n{more}</openviking-session>\n\n\
             <openviking-context source=\"startup\">\nOpenViking memory for this user and \
             workspace (past sessions and saved knowledge; live instructions take precedence). \
             Expand any viking:// URI with the OpenViking MCP read or search tools.\n\
             <user-profile uri=\"viking://~/memories/profile.md\">\nPrefers small commits.\n\
             </user-profile>\n</openviking-context>"
        )
    }
}

/// What `SessionStart` returns for the new conversation `c`, without the latency of `/health`.
fn start(plugin: &Plugin, more: &Value, envs: &[(&str, &str)]) -> Value {
    let mut reply = plugin.hook("session-start", "c", more, envs);
    if let Some((before, after)) = reply.split_once("latency=") {
        let after = after.trim_start_matches(|c: char| c.is_ascii_digit());
        reply = format!("{before}latency={after}");
    }
    serde_json::from_str(&reply).unwrap()
}

/// The reply that shows the user these sentences and gives the model `texts`, a step for each.
fn reply(sentences: &[&str], texts: &[String]) -> Value {
    let line = json!({"systemMessage": {"systemMessage": "",
        "metadata": {"user_markdown": sentences.join(" ")}}});
    let texts = texts
        .iter()
        .map(|text| json!({"systemMessage": {"systemMessage": text}}));
    json!({"injectSteps": std::iter::once(line).chain(texts).collect::<Vec<_>>()})
}

// ── The reasons ────────────────────────────────────────────────────────────

/// Something else answers in the place of `OpenViking`, nothing comes back in time, or nobody
/// listens. The line says that messages are kept only when there are any, and `usageView` is
/// about the sources of an answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_does_not_answer() {
    let expected = reply(&[NO_ANSWER, KEPT, DOCTOR], &[]);
    let bench = Bench::start().await;
    bench.reply(HEALTH, 200, "<html>Sign in to continue</html>");
    assert_eq!(bench.session(&[]), expected, "a login page");

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let plugin = Plugin::new(&format!("http://{}", listener.local_addr().unwrap()));
    let session = |envs: &[(&str, &str)]| start(&plugin, &json!({}), envs);
    // The system accepts the connections, and nobody ever reads from them.
    let budget = ("OPENVIKING_SESSION_START_TIMEOUT_MS", "1000");
    assert_eq!(session(&[budget]), expected, "silence");
    drop(listener);
    assert_eq!(session(&[]), expected, "a closed port");

    assert_eq!(session(&[("OPENVIKING_USAGE_VIEW", "off")]), expected);
    let not_captured = session(&[("OPENVIKING_AUTO_CAPTURE", "0")]);
    assert_eq!(not_captured, reply(&[NO_ANSWER, DOCTOR], &[]));
}

/// The line names the code, and the debug log says the same: no address, no key and nothing of
/// what the server said.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_refuses_the_key() {
    let bench = Bench::start().await;
    let log = bench.plugin.temp.path().join("debug.jsonl");
    let debug = [
        ("OPENVIKING_DEBUG", "1"),
        ("OPENVIKING_DEBUG_LOG", log.to_str().unwrap()),
    ];
    bench.fail(HEALTH, 401);
    bench.fail(STATUS, 401);
    let expected = reply(&[REFUSED, KEPT, DOCTOR], &[]);
    assert_eq!(bench.session(&debug), expected);

    let logged = fs::read_to_string(&log).unwrap();
    let entries: Vec<Value> = logged
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["component"] == "hook.session_start")
        .map(|entry| json!([entry["stage"], entry["detail"]]))
        .collect();
    let reason = json!({"reason": "the server refuses the API key (401)"});
    assert_eq!(entries, [json!(["notice", reason])], "{logged}");

    // A gateway in front of it, say.
    bench.fail(HEALTH, 403);
    bench.reply(STATUS, 200, "<html>Sign in to continue</html>");
    let expected = reply(&[FORBIDDEN, KEPT, DOCTOR], &[]);
    assert_eq!(bench.session(&[]), expected);

    // Nobody has set a key yet.
    let settings = json!({"url": bench.url, "plugin": {"antigravity": {"enabled": true}}});
    fs::write(&bench.plugin.paths.cli_conf, settings.to_string()).unwrap();
    bench.fail(HEALTH, 401);
    let expected = reply(&[NO_KEY, KEPT, DOCTOR], &[]);
    assert_eq!(bench.session(&[]), expected);
}

/// The offline queue keeps what a server in trouble does not take, and gives up on what the
/// address does not have.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_answers_with_an_error() {
    let bench = Bench::start().await;
    bench.fail(HEALTH, 503);
    let expected = reply(&[UNAVAILABLE, KEPT, DOCTOR], &[]);
    assert_eq!(bench.session(&[]), expected);
    bench.reply(HEALTH, 404, "<html>Not Found</html>");
    let expected = reply(&[NOT_FOUND, DOCTOR], &[]);
    assert_eq!(bench.session(&[]), expected);
}

// ── What the model gets ────────────────────────────────────────────────────

/// A healthy server brings no line. An older one answers `/health` without looking at the key:
/// the user gets the line then, and the model the same block as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_server_refuses_the_key_only_elsewhere() {
    let bench = Bench::start().await;
    let healthy = json!({"systemMessage": {"systemMessage": bench.block("alice", "")}});
    assert_eq!(bench.session(&[]), json!({"injectSteps": [healthy]}));

    bench.fail(STATUS, 401);
    let block = bench.block("authenticated", "");
    let expected = reply(&[REFUSED, KEPT, DOCTOR], &[block]);
    assert_eq!(bench.session(&[]), expected);
}

/// The model keeps its warning about a root key, in a step of its own: agy hides a step from it
/// that has a line for the user.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_warning_about_a_root_key_follows_the_line() {
    let warning = "warning: OpenViking returned HTTP 403 Forbidden (likely `server.root_api_key` \
        used as client key). Configure a User/Admin Key via `ov config` in \
        `~/.openviking/ovcli.conf`.\n";
    let bench = Bench::start().await;
    bench.fail(STATUS, 403);
    let block = bench.block("authenticated", warning);
    let expected = reply(&[FORBIDDEN, KEPT, DOCTOR], &[block]);
    assert_eq!(bench.session(&[]), expected, "/health does not mind");

    bench.fail(HEALTH, 403);
    let alone = format!("<openviking-session>\nstatus: warning\n{warning}</openviking-session>");
    let expected = reply(&[FORBIDDEN, KEPT, DOCTOR], &[alone]);
    assert_eq!(bench.session(&[]), expected, "/health refuses it too");
}

// ── When there is no line ──────────────────────────────────────────────────

/// Nothing is missing where no memories are due: in a subagent, a bypassed session or directory,
/// and with the plugin switched off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_line_where_no_memories_are_due() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let plugin = Plugin::new(&format!("http://{}", closed.local_addr().unwrap()));
    drop(closed);
    let main = json!({"rootConversationId": "c"});
    let expected = reply(&[NO_ANSWER, KEPT, DOCTOR], &[]);
    assert_eq!(start(&plugin, &main, &[]), expected);

    let subagent = json!({"rootConversationId": "main"});
    assert_eq!(start(&plugin, &subagent, &[]), json!({}), "subagent");
    let here = plugin.temp.path().display().to_string();
    for off in [
        ("OPENVIKING_BYPASS_SESSION", "1"),
        ("OPENVIKING_BYPASS_SESSION_PATTERNS", &here),
        ("OPENVIKING_MEMORY_ENABLED", "0"),
    ] {
        assert_eq!(start(&plugin, &main, &[off]), json!({}), "{off:?}");
    }
}

/// `/health` decides, whatever the other reads do. When they hang or fail, the model gets what
/// there is; when `/health` fails, nobody waits for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_other_reads_do_not_matter() {
    let only = |text: &str| json!({"injectSteps": [{"systemMessage": {"systemMessage": text}}]});
    let bench = Bench::start().await;
    bench.hang("api/v1/skills");
    bench.hang("api/v1/fs/ls");
    let budget = ("OPENVIKING_SESSION_START_TIMEOUT_MS", "2000");
    let block = bench.block("alice", "");
    let expected = only(&block);
    assert_eq!(bench.session(&[budget]), expected, "the lists hang");

    bench.fail("api/v1/content/read", 500);
    let (session, _) = block.split_once("\n\n").unwrap();
    let expected = only(session);
    assert_eq!(bench.session(&[budget]), expected, "the profile fails too");

    bench.fail(HEALTH, 503);
    let started = std::time::Instant::now();
    let expected = reply(&[UNAVAILABLE, KEPT, DOCTOR], &[]);
    assert_eq!(bench.session(&[]), expected, "/health fails");
    // The reads have 9.5 seconds.
    assert!(
        started.elapsed() < Duration::from_secs(7),
        "it waited for the reads"
    );
}

/// A certificate that the bundled roots do not know makes the client send every request twice.
/// Both attempts share one time limit: with two of them, the hook would run out of time here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_server_with_an_unknown_certificate() {
    use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

    let own = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(own.key_pair.serialize_der()));
    let tls = tokio_rustls::rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![own.cert.der().clone()], key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let plugin = Plugin::new(&format!("https://{}", listener.local_addr().unwrap()));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1_500)).await;
                let _ = acceptor.accept(stream).await;
            });
        }
    });
    let budget = ("OPENVIKING_SESSION_START_TIMEOUT_MS", "2500");
    let expected = reply(&[NO_ANSWER, KEPT, DOCTOR], &[]);
    assert_eq!(start(&plugin, &json!({}), &[budget]), expected);
}
