//! The settings of a session, which are its commit policy and its event tags: when a capture sends
//! them again, and what it makes of a 404.

use super::learned::HOUR_MS;
use super::private_turns::{user, Plugin};
use super::resume::Recorder;
use super::*;

const SETTINGS: &str = "PATCH sessions/agy-c/config";
const LOOK: &str = "GET sessions/agy-c";
const COMMIT: &str = "POST sessions/agy-c/commit";

/// The settings that a run sent, and how that ended according to its report.
type Sent = (Vec<Value>, Value);

/// One conversation that several runs of the capture worker work on.
struct Conversation {
    server: Arc<Recorder>,
    plugin: Plugin,
    records: Vec<Value>,
    tag: &'static str,
    _running: SpawnedServer,
}

impl Conversation {
    async fn new() -> Self {
        let (server, url, running) = Recorder::start().await;
        Self {
            server,
            plugin: Plugin::new(&url),
            records: Vec::new(),
            tag: "team=core",
            _running: running,
        }
    }

    /// One whose settings the server accepted with its first message.
    async fn captured() -> Self {
        let mut conversation = Self::new().await;
        assert_eq!(conversation.message(&[]), sent("team=core", "set"));
        conversation
    }

    /// Runs the worker after one more message.
    fn message(&mut self, more: &[&str]) -> Sent {
        self.records.push(user(self.records.len() as u64, "go on"));
        self.plugin.transcript("c", &self.records);
        self.run(more)
    }

    fn run(&self, more: &[&str]) -> Sent {
        let report = self.plugin.paths.plugin_data.join("last-capture.json");
        let _ = fs::remove_file(&report);
        let earlier = self.server.requests_to(SETTINGS).len();
        self.plugin
            .worker("c", more, &[("OPENVIKING_EVENT_TAGS", self.tag)]);
        let report: Value = serde_json::from_slice(&fs::read(report).unwrap()).unwrap();
        let settings = self.server.requests_to(SETTINGS).split_off(earlier);
        (settings, report["commit_policy"].clone())
    }

    /// Commits what is there, as the sweep does. Returns how that ended and what the state still
    /// counts as uncommitted.
    fn finalize(&self) -> (Value, Value) {
        self.run(&["--finalize"]);
        let report = self.plugin.paths.plugin_data.join("last-capture.json");
        let report: Value = serde_json::from_slice(&fs::read(report).unwrap()).unwrap();
        let state = self.plugin.state("c");
        (report["commit"].clone(), state["uncommitted_turns"].clone())
    }

    /// The same after the user has changed the settings to another server.
    async fn moved(self) -> Self {
        let (server, url, running) = Recorder::start().await;
        setup_test_ovcli(self.plugin.temp.path(), &url, "key");
        Self {
            server,
            _running: running,
            ..self
        }
    }

    /// What the state says about the settings.
    fn stored(&self) -> [Value; 4] {
        let state = self.plugin.state("c");
        [
            "commit_policy",
            "event_tags",
            "session_config_ms",
            "commit_policy_unsupported",
        ]
        .map(|field| state[field].clone())
    }

    /// When the server last accepted the settings, 0 when the state does not say.
    fn accepted_ms(&self) -> u64 {
        self.stored()[2].as_u64().unwrap_or(0)
    }

    /// Makes the last acceptance in the state this many hours old, and returns its time.
    fn accepted_hours_ago(&self, hours: u64) -> u64 {
        let at = now_ms() - hours * HOUR_MS;
        let mut state = self.plugin.state("c");
        state["session_config_ms"] = json!(at);
        write_state(&self.plugin.paths, "c", state);
        at
    }
}

fn settings(tag: &str) -> Value {
    let policy = json!({"pending_token_threshold": 100_000, "message_count_threshold": 0,
        "idle_timeout_seconds": 1_800, "keep_recent_count": 0, "min_commit_interval_seconds": 0});
    json!({"auto_commit_policy": policy, "memory_extraction_config": {"events": {"tags": [tag]}}})
}

fn sent(tag: &str, outcome: &str) -> Sent {
    (vec![settings(tag)], json!(outcome))
}

fn nothing(outcome: &str) -> Sent {
    (Vec::new(), json!(outcome))
}

fn error(code: &str, message: &str) -> Value {
    json!({"status": "error", "error": {"code": code, "message": message}})
}

/// The server can have deleted a session that had no activity for a day, and the next message
/// creates it without its settings. So they go out with that message once more, and not again
/// before another day.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_go_out_again_after_a_day() {
    let mut conversation = Conversation::captured().await;
    conversation.accepted_hours_ago(25);
    let before = now_ms();
    assert_eq!(conversation.message(&[]), sent("team=core", "set"));
    assert!(conversation.accepted_ms() >= before);
    assert_eq!(conversation.message(&[]), nothing("kept"));

    let at = conversation.accepted_hours_ago(23);
    assert_eq!(conversation.message(&[]), nothing("kept"));
    assert_eq!(conversation.accepted_ms(), at, "nothing was accepted");
}

/// The state of an earlier version does not say when the server accepted the settings.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_accepted_at_an_unknown_time_go_out_once_more() {
    let mut conversation = Conversation::captured().await;
    let mut state = conversation.plugin.state("c");
    state.as_object_mut().unwrap().remove("session_config_ms");
    assert!(state["commit_policy"].is_string(), "{state}");
    write_state(&conversation.plugin.paths, "c", state);
    assert_eq!(conversation.message(&[]), sent("team=core", "set"));
    assert_eq!(conversation.message(&[]), nothing("kept"));
}

/// Every acceptance counts, whatever the request went out for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_state_says_when_the_settings_were_accepted() {
    let before = now_ms();
    let mut conversation = Conversation::captured().await;
    assert!(conversation.accepted_ms() >= before, "the first time");
    let at = conversation.accepted_hours_ago(1);
    conversation.tag = "team=web";
    assert_eq!(conversation.message(&[]), sent("team=web", "set"));
    assert!(conversation.accepted_ms() > at, "after a change");
}

/// Only a message proves that the session exists, or creates it. A run that delivers none leaves
/// the settings to the next one that does, which sends them before it commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_settings_wait_for_a_message() {
    let mut conversation = Conversation::captured().await;
    conversation.accepted_hours_ago(25);
    assert_eq!(conversation.run(&["--finalize"]), nothing("kept"));
    let commits = conversation.server.requests_to(COMMIT);
    assert_eq!(commits.len(), 1, "it had something to commit");

    let messages = "POST sessions/agy-c/messages";
    let away = error("UNAVAILABLE", "restarting");
    conversation.server.reply(messages, 503, away);
    assert_eq!(conversation.message(&[]), (vec![], Value::Null), "queued");

    let taken = json!({"status": "ok"});
    conversation.server.reply(messages, 200, taken);
    assert_eq!(
        conversation.message(&["--finalize"]),
        sent("team=core", "set")
    );
    let requests = conversation.server.requests_to("");
    let commit = json!({"keep_recent_count": 0});
    assert_eq!(
        requests[requests.len() - 2..],
        [settings("team=core"), commit]
    );
}

/// Settings that the server did not take stay as old as they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_go_out_again_after_an_error() {
    let mut conversation = Conversation::captured().await;
    conversation.accepted_hours_ago(25);
    let stored = conversation.stored();
    let broken = error("INTERNAL", "Internal server error");
    conversation.server.reply(SETTINGS, 500, broken);
    assert_eq!(conversation.message(&[]), sent("team=core", "failed"));
    assert_eq!(conversation.stored(), stored);

    conversation.server.reply_as_usual();
    assert_eq!(conversation.message(&[]), sent("team=core", "set"));
    assert_eq!(conversation.message(&[]), nothing("kept"));
}

/// The branch has changed, there is no message to deliver, and the server has deleted the session.
/// It still has the endpoint, so the new tag goes out with the next message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_session_gets_changed_settings_later() {
    let mut conversation = Conversation::captured().await;
    let stored = conversation.stored();
    conversation.tag = "branch=next";
    let gone = error("NOT_FOUND", "Session agy-c not found");
    for request in [SETTINGS, LOOK, COMMIT] {
        conversation.server.reply(request, 404, gone.clone());
    }
    assert_eq!(
        conversation.run(&["--finalize"]),
        sent("branch=next", "failed")
    );
    assert_eq!(conversation.stored(), stored);

    conversation.server.reply_as_usual();
    assert_eq!(conversation.message(&[]), sent("branch=next", "set"));
    assert_eq!(conversation.message(&[]), nothing("kept"));
}

/// Servers before 0.4.14 do not have the endpoint. A 404 for the session is not that: the server
/// answers it with the same code as an unknown path, but with another message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_session_is_not_a_missing_endpoint() {
    let not_found = |message: &str| error("NOT_FOUND", message);
    for (status, reply, outcome) in [
        (404, not_found("Session agy-c not found"), "failed"),
        (404, not_found("Session not found: agy-c"), "failed"),
        (404, not_found("Not Found"), "unsupported"),
        (404, json!({"detail": "Not Found"}), "unsupported"),
        (405, error("UNKNOWN", "Method Not Allowed"), "unsupported"),
    ] {
        let mut conversation = Conversation::new().await;
        conversation.server.reply(SETTINGS, status, reply.clone());
        assert_eq!(
            conversation.message(&[]),
            sent("team=core", outcome),
            "{reply}"
        );
        let (marked, next) = match outcome {
            "failed" => (Value::Null, sent("team=core", "set")),
            _ => (json!(true), nothing("unsupported")),
        };
        let nothing_accepted = [Value::Null, Value::Null, Value::Null, marked];
        assert_eq!(conversation.stored(), nothing_accepted, "{reply}");
        conversation.server.reply_as_usual();
        assert_eq!(conversation.message(&[]), next, "{reply}");
    }
}

/// What one server has accepted says nothing about another, such as the one that the user has moved
/// to while the conversation goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_go_out_to_another_server() {
    let mut conversation = Conversation::captured().await.moved().await;
    assert_eq!(conversation.message(&[]), sent("team=core", "set"));
    assert_eq!(conversation.message(&[]), nothing("kept"));
}

/// What was not committed is gone with the session. Otherwise the sweep comes back to it for good,
/// and the doctor calls it a refused commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_session_has_nothing_to_commit() {
    let conversation = Conversation::captured().await;
    let gone = error("NOT_FOUND", "Session agy-c not found");
    for request in [LOOK, COMMIT] {
        conversation.server.reply(request, 404, gone.clone());
    }
    assert_eq!(conversation.finalize(), (json!("skipped"), json!(0)));
    assert_eq!(conversation.server.requests_to(COMMIT), [json!(null); 0]);

    let requests = conversation.server.requests_to("").len();
    conversation.plugin.worker("c", &["--finalize"], &[]);
    assert_eq!(conversation.server.requests_to("").len(), requests);
}

/// Another server never had the session. The turns still wait on the first one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_another_server_lacks_stays_uncommitted() {
    let conversation = Conversation::captured().await.moved().await;
    let unknown = error("NOT_FOUND", "Session agy-c not found");
    for request in [LOOK, COMMIT] {
        conversation.server.reply(request, 404, unknown.clone());
    }
    assert_eq!(conversation.finalize(), (json!("failed"), json!(1)));
}

/// Only a 404 for the session itself says that it is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_nobody_calls_gone_is_committed() {
    for (status, reply) in [
        (404, json!({"detail": "Not Found"})),
        (404, error("NOT_FOUND", "Not Found")),
        (500, error("INTERNAL", "Internal server error")),
    ] {
        let conversation = Conversation::captured().await;
        conversation.server.reply(LOOK, status, reply.clone());
        let ended = conversation.finalize();
        assert_eq!(ended, (json!("committed"), json!(0)), "{reply}");
    }
}
