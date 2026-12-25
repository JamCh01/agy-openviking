//! How long recall holds up a message: a slow server gets the time it needs, and one that does not
//! answer at all costs that time only now and then.

use super::private_turns::Plugin;
use super::*;

const QUESTION: &str = "How do we deploy the gateway?";
/// A server that answers a short question after longer than the short deadline of 3.8 s.
const SLOW_MS: usize = 4_500;
const NEVER_MS: usize = 600_000;
/// The long deadline of the tests that wait for it. It cannot be shorter than the short one.
const LONG: (&str, &str) = ("OPENVIKING_RECALL_LONG_TIMEOUT_MS", "4000");
const MINUTE_MS: u64 = 60_000;

/// A mock server, and an installation of the plugin that uses it without any setting of recall.
struct Bench {
    mock: Arc<MockServerState>,
    plugin: Plugin,
    conversations: AtomicUsize,
    _server: SpawnedServer,
}

impl Bench {
    async fn start(search_delay_ms: usize) -> Self {
        let mock = Arc::new(MockServerState::default());
        mock.search_delay_ms
            .store(search_delay_ms, Ordering::SeqCst);
        let server = spawn_mock_ov_server(mock.clone()).await;
        Self {
            mock,
            plugin: Plugin::new(&format!("http://{}", server.addr)),
            conversations: AtomicUsize::new(0),
            _server: server,
        }
    }

    /// From here on the server takes this long to answer.
    fn answers_after(&self, ms: usize) {
        self.mock.search_delay_ms.store(ms, Ordering::SeqCst);
    }

    /// Sends `message` as the first one of a new conversation. Returns whether the hook injected
    /// something, and what it wrote about the recall.
    fn ask(&self, message: &str, envs: &[(&str, &str)]) -> (bool, Value) {
        let id = self.conversations.fetch_add(1, Ordering::SeqCst);
        let input = json!({"lastUserInput": message, "invocationNum": 0});
        let reply = self
            .plugin
            .hook("pre-invocation", &format!("c{id}"), &input, envs);
        (reply.contains("Recalled note for:"), self.last_recall())
    }

    fn last_recall(&self) -> Value {
        serde_json::from_slice(&fs::read(self.last_recall_path()).unwrap()).unwrap()
    }

    fn last_recall_path(&self) -> PathBuf {
        self.plugin.paths.plugin_data.join("last-recall.json")
    }

    /// Moves the timeout that the hook wrote down so far into the past.
    fn timed_out_ago(&self, ms: u64) {
        let mut last = self.last_recall();
        assert!(last["timed_out_at_ms"].is_u64(), "{last}");
        last["timed_out_at_ms"] = json!(now_ms() - ms);
        fs::write(self.last_recall_path(), last.to_string()).unwrap();
    }

    fn status(&self, args: &[&str], envs: &[(&str, &str)]) -> String {
        let envs = self.plugin.envs(envs);
        let out = run_with(&[&["status", "--offline"], args].concat(), &envs);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        out.stdout
    }
}

fn now_ms() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    u64::try_from(now.unwrap().as_millis()).unwrap()
}

/// 3.8 s used to be the end for a short message, so a server that takes longer never helped with
/// one. Whoever sets `recallTimeoutMs` still decides how long a short message waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_message_waits_for_a_slow_server() {
    let bench = Bench::start(SLOW_MS).await;
    let (injected, last) = bench.ask(QUESTION, &[]);
    assert!(injected, "{last}");
    assert_eq!(last["deadline_ms"], 15_000, "{last}");
    assert_eq!(last.get("timed_out_at_ms"), None, "{last}");

    let own = [("OPENVIKING_RECALL_TIMEOUT_MS", "1000")];
    let (injected, last) = bench.ask(QUESTION, &own);
    assert!(!injected, "{last}");
    assert_eq!(last["deadline_ms"], 1_000, "{last}");
}

/// A server that does not answer costs one message the long deadline. The short ones of the next
/// five minutes get the short deadline, unless the server answers before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stuck_server_holds_up_one_message_in_five_minutes() {
    let bench = Bench::start(NEVER_MS).await;
    let before = now_ms();
    let (injected, first) = bench.ask(QUESTION, &[LONG]);
    assert!(!injected, "{first}");
    assert_eq!(first["deadline_ms"], 4_000, "{first}");
    let timed_out = first["timed_out_at_ms"].as_u64().unwrap();
    assert!((before + 4_000..=now_ms()).contains(&timed_out), "{first}");

    // The short wait does not put the next long one off.
    let (_, second) = bench.ask(QUESTION, &[LONG]);
    assert_eq!(second["deadline_ms"], 3_800, "{second}");
    assert_eq!(second["outcome"], "failed", "{second}");
    assert_eq!(second["timed_out_at_ms"], timed_out, "{second}");

    // An answer ends it, and so does the time.
    bench.answers_after(0);
    bench.timed_out_ago(5 * MINUTE_MS - 10_000);
    let (injected, last) = bench.ask(QUESTION, &[]);
    assert!(injected, "{last}");
    assert_eq!(last["deadline_ms"], 3_800, "{last}");
    assert_eq!(last.get("timed_out_at_ms"), None, "{last}");
    assert_eq!(bench.ask(QUESTION, &[]).1["deadline_ms"], 15_000);

    fs::write(bench.last_recall_path(), first.to_string()).unwrap();
    bench.timed_out_ago(5 * MINUTE_MS + 10_000);
    assert_eq!(bench.ask(QUESTION, &[]).1["deadline_ms"], 15_000);
}

/// Another error says nothing about how long the server takes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_neither_starts_nor_ends_the_short_deadline() {
    let bench = Bench::start(0).await;
    // Nobody listens there.
    let refused = [
        ("OPENVIKING_CREDENTIAL_SOURCE", "env"),
        ("OPENVIKING_URL", "http://127.0.0.1:9"),
        ("OPENVIKING_API_KEY", "key"),
    ];
    let (_, last) = bench.ask(QUESTION, &refused);
    assert_eq!(last["outcome"], "failed", "{last}");
    assert_eq!(last.get("timed_out_at_ms"), None, "{last}");

    let mut last = last;
    let timed_out = now_ms() - MINUTE_MS;
    last["timed_out_at_ms"] = json!(timed_out);
    fs::write(bench.last_recall_path(), last.to_string()).unwrap();
    let (_, last) = bench.ask(QUESTION, &refused);
    assert_eq!(last["deadline_ms"], 3_800, "{last}");
    assert_eq!(last["timed_out_at_ms"], timed_out, "{last}");
}

/// `status` says how long a message waits now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_shows_the_deadline_that_applies_now() {
    let bench = Bench::start(0).await;
    let deadline = |envs: &[(&str, &str)]| {
        let report: Value = serde_json::from_str(&bench.status(&["--json"], envs)).unwrap();
        report["recall_deadline"].as_str().unwrap().to_string()
    };
    let own = [("OPENVIKING_RECALL_TIMEOUT_MS", "3800")];
    assert_eq!(deadline(&[]), "15000 ms");
    assert_eq!(deadline(&own), "3800–15000 ms by prompt length");

    let (_, mut last) = bench.ask(QUESTION, &[]);
    last["timed_out_at_ms"] = json!(now_ms() - MINUTE_MS);
    fs::write(bench.last_recall_path(), last.to_string()).unwrap();
    let after = "3800–15000 ms by prompt length (after a timeout)";
    assert_eq!(deadline(&[]), after);
    assert_eq!(deadline(&own), "3800–15000 ms by prompt length");
    let text = bench.status(&[], &[]);
    assert!(text.contains(&format!(" · {after} · ")), "{text}");
}
