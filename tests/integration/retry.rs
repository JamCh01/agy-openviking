//! `ov-agy retry` and the check of the extraction in `ov-agy doctor`, against the in-memory
//! `OpenViking` of `learned.rs`.

use super::host::write_state_in;
use super::learned::{
    hash, shown, task_completed, Archive, Retry, Setup, DAY_MS, HALF_HOUR_MS, HOUR_MS, RATE_LIMIT,
};
use super::*;

const TIMEOUT: &str = "Request timed out.";
pub(super) const TOO_LONG: &str =
    "Memory extraction aborted: Response was cut off by the output-token \
                        budget (finish_reason='length', output cap=32768 tokens)";
const NO_JSON: &str = "Memory extraction aborted: the answer is no JSON";

/// By how much a debug build shortens every waiting time. A release build ignores it.
pub(super) const HURRY: &str = "OV_AGY_TEST_HURRY";

/// An age that stays `n` full days however long a test takes.
fn days(n: u64) -> u64 {
    n * DAY_MS + HALF_HOUR_MS
}

/// Each line with single spaces, so that a test need not count those of the layout.
pub(super) fn squeezed(text: &str) -> String {
    let words = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
    text.lines().map(|line| words(line) + "\n").collect()
}

impl Setup {
    fn retry(&self, args: &[&str]) -> CommandOutput {
        self.run("retry", args, &[(HURRY, "20")])
    }

    /// Conversations `c1`, `c2`, … with one commit each. The first one failed first, and they all
    /// failed within the last 7 days.
    fn failed_in_order(&self, count: u64) {
        for n in 1..=count {
            self.captured(&format!("c{n}"), &json!({}));
            let age = days(1) + (count - n) * HOUR_MS;
            let session = format!("agy-c{n}");
            self.store
                .session(&session, vec![Archive::failed(age, TIMEOUT)]);
        }
    }

    /// The sessions a retry was sent for since the last call.
    fn posted(&self) -> Vec<String> {
        let requests = self.store.take_requests().into_iter();
        let posted = requests.filter_map(|request| {
            let path = request.strip_prefix("POST sessions/")?;
            path.split_once('/').map(|(session, _)| session.to_string())
        });
        posted.collect()
    }
}

/// A task that ends with this error.
fn fails(error: &str) -> Retry {
    Retry::Task(vec![json!({"status": "failed", "error": error})])
}

// ── The list ───────────────────────────────────────────────────────────────

/// Without `--yes` it shows what it would do, for every product on this machine, and does nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_yes_the_failed_commits_are_only_listed() {
    let t = Setup::new().await;
    t.captured("c1", &json!({}));
    t.captured("s1", &json!({"root_conversation_id": "c1"}));
    let desktop = t.home.data_dir("antigravity", "openviking");
    write_state_in(&desktop, "d1", 3600, json!({}));
    let of_c1 = vec![
        Archive::without_record(days(5)),
        Archive::failed(days(2), RATE_LIMIT),
        Archive::running(HOUR_MS),
    ];
    t.store.session("agy-c1", of_c1);
    let overloaded = "Error code: 503 - overloaded";
    for (id, age, error) in [
        ("agy-s1", days(3), TIMEOUT),
        ("agy-d1", days(1), overloaded),
        ("agy-from-another-machine", days(1), TIMEOUT),
    ] {
        t.store.session(id, vec![Archive::failed(age, error)]);
    }

    let before = t.files();
    let out = t.retry(&[]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let expected = "\
3 failed commits of the last 7 days, the oldest first:
  s1                                    archive_001  3d ago    timeout (504)
  c1                                    archive_002  2d ago    rate limit (429)
  d1                                    archive_001  1d ago    model not available (503)

Nothing has been retried. With --yes the server extracts memories from these commits again, one \
after the other. Each one takes several calls of its model, and some minutes.
  <ov-agy> retry --yes
";
    assert_eq!(shown(&out), expected);
    let requests = t.store.take_requests();
    assert!(
        requests.iter().all(|request| request.starts_with("GET ")),
        "{requests:#?}"
    );
    assert_eq!(t.files(), before, "it must not write");

    // It lists what the same options would retry.
    let out = t.retry(&["--limit", "2", "--days", "30"]);
    let shown = squeezed(&shown(&out));
    let start = "3 failed commits of the last 30 days, the oldest 2:\n s1 archive_001 ";
    assert!(shown.starts_with(&start.replace("\n ", "\n")), "{shown}");
    assert!(!shown.contains("d1"), "{shown}");
    assert!(shown.ends_with("\n<ov-agy> retry --days 30 --limit 2 --yes\n"));
}

/// A long list is cut, and only the errors it shows are read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_list_of_failed_commits_is_cut() {
    let t = Setup::new().await;
    t.failed_in_order(23);
    let out = t.retry(&[]);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let shown = squeezed(&out.stdout);
    assert!(
        shown.contains("\nc20 archive_001 1d ago timeout (504)\n… and 3 more\n"),
        "{shown}"
    );
    let requests = t.store.take_requests().into_iter();
    let errors = requests.filter(|request| request.ends_with(".failed.json"));
    assert_eq!(errors.count(), 20);
}

/// What helps against [`TOO_LONG`], which no retry can change.
const SETTINGS: &str = "raise `max_tokens` in the `vlm` section of the server's ov.conf (32768 \
                        when unset) or switch off the model's reasoning, which counts as output, \
                        for example with `\"extra_request_body\": {\"thinking\": {\"type\": \
                        \"disabled\"}}`, and restart the server";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_output_limit_comes_with_the_settings_of_the_server() {
    let t = Setup::new().await;
    t.failed_in_order(2);
    let out = t.retry(&[]);
    assert!(!out.stdout.contains("max_tokens"), "{}", out.stdout);

    let too_long = vec![Archive::failed(days(1), TOO_LONG)];
    t.store.session("agy-c2", too_long);
    let advice = format!(
        "\n\nFor the model output limit, {SETTINGS}. Without that, a retry can only hope for a \
         shorter answer.\n\n"
    );
    let out = t.retry(&[]);
    let list = format!("c2 archive_001 1d ago model output limit{advice}Nothing has been retried.");
    let shown = squeezed(&out.stdout);
    assert!(shown.contains(&list), "{shown}");

    t.store.on_retry("agy-c2/archive_001", fails(TOO_LONG));
    let out = t.retry(&["--yes"]);
    let end = format!(
        "c2 archive_001 failed again: model output limit{advice}1 extracted, 1 failed again.\n"
    );
    let shown = squeezed(&out.stdout);
    assert!(shown.ends_with(&end), "{shown}");

    t.store.on_retry("agy-c2/archive_001", fails(TIMEOUT));
    let out = t.retry(&["--yes"]);
    assert!(out.stdout.contains("failed again: timeout"));
    assert!(!out.stdout.contains("max_tokens"), "{}", out.stdout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_failed_is_a_success() {
    let t = Setup::new().await;
    for (args, said) in [
        (&[][..], "No commit of the last 7 days failed.\n"),
        (
            &["--days", "1", "--yes"],
            "No commit of the last day failed.\n",
        ),
        (&["c1", "--yes"], "No commit of conversation c1 failed.\n"),
    ] {
        t.captured("c1", &json!({}));
        let archives = vec![Archive::without_record(DAY_MS), Archive::running(HOUR_MS)];
        t.store.session("agy-c1", archives);
        let out = t.retry(args);
        assert_eq!((out.exit_code, out.stdout.as_str()), (0, said), "{args:?}");
    }
    assert_eq!(t.posted(), Vec::<String>::new());
}

// ── The retry ──────────────────────────────────────────────────────────────

/// The oldest failure comes first, and the next one only after the server has ended it. Nothing
/// leaves the machine but the session, the archive and the hash of its messages.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn yes_retries_one_after_the_other() {
    let t = Setup::new().await;
    t.captured("c1", &json!({}));
    t.captured("c2", &json!({}));
    let extracted = Archive::without_record(days(5));
    let failed = |n: u64| Archive::failed(days(n), TIMEOUT);
    t.store
        .session("agy-c1", vec![failed(4), extracted, failed(2)]);
    t.store.session("agy-c2", vec![failed(3)]);

    let before = t.files();
    let out = t.retry(&["--yes"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let expected = "\
Retrying 3 failed commits of the last 7 days, the oldest first:
  c1                                    archive_001  started
  c1                                    archive_001  extracted: 2 added, 1 changed
  c2                                    archive_001  started
  c2                                    archive_001  extracted: 2 added, 1 changed
  c1                                    archive_003  started
  c1                                    archive_003  extracted: 2 added, 1 changed

3 extracted.
";
    assert_eq!(out.stdout, expected);
    assert_eq!(t.files(), before, "it must not write");

    let mut expected = Vec::new();
    for (task, (session, archive, age)) in [
        ("agy-c1", "archive_001", days(4)),
        ("agy-c2", "archive_001", days(3)),
        ("agy-c1", "archive_003", days(2)),
    ]
    .into_iter()
    .enumerate()
    {
        let task = format!("GET tasks/task-{}", task + 1);
        let hash = hash(age);
        expected.extend([
            format!("GET content/read {session}/{archive}/.meta.json"),
            format!(
                "POST sessions/{session}/archives/{archive}/retry \
                 {{\"expected_messages_sha256\":\"{hash}\"}}"
            ),
            task.clone(),
            task,
            format!("GET content/read {session}/{archive}/memory_diff.json"),
        ]);
    }
    let mut requests = t.store.take_requests();
    requests.retain(|request| !request.starts_with("GET fs/tree"));
    assert_eq!(requests, expected);

    // They are extracted, so a second run has nothing to do.
    let out = t.retry(&["--yes"]);
    assert_eq!(out.stdout, "No commit of the last 7 days failed.\n");
    assert_eq!(t.posted(), Vec::<String>::new());
}

/// One that cannot be retried does not count, or a limit would never get past it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limit_takes_the_oldest_and_says_how_to_go_on() {
    let t = Setup::new().await;
    t.failed_in_order(4);
    let without_hash = Archive::failed(days(2), TIMEOUT).with(".meta.json", "{}", days(2));
    t.store.session("agy-c1", vec![without_hash]);
    let out = t.retry(&["--limit", "2", "--yes"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert_eq!(t.posted(), ["agy-c2", "agy-c3"]);
    let shown = squeezed(&shown(&out));
    let start = "Retrying at most 2 of 4 failed commits of the last 7 days, the oldest first:\n\
                 c1 archive_001 skipped: ";
    assert!(shown.starts_with(start), "{shown}");
    let end = "\n\n2 extracted, 1 skipped, 1 left. Go on with the rest:\n\
               <ov-agy> retry --limit 2 --yes\n";
    assert!(shown.ends_with(end), "{shown}");
}

/// Such a failure says that the model is not there, so the next commit would only fail as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_of_the_model_stops_it() {
    let t = Setup::new().await;
    t.failed_in_order(3);
    for (error, reason) in [
        (RATE_LIMIT, "rate limit (429)"),
        ("insufficient_quota", "quota used up"),
        (TIMEOUT, "timeout (504)"),
        ("Error code: 503 - busy", "model not available (503)"),
        ("Error code: 401 - no", "credentials refused (401)"),
        ("Connection error.", "no connection to the model"),
    ] {
        t.store.on_retry("agy-c1/archive_001", fails(error));
        let out = t.retry(&["--yes"]);
        assert_eq!((out.exit_code, out.stderr.as_str()), (1, ""), "{error}");
        assert_eq!(t.posted(), ["agy-c1"], "{error}");
        let expected = format!(
            "\
Retrying 3 failed commits of the last 7 days, the oldest first:
c1 archive_001 started
c1 archive_001 failed again: {reason}

1 failed again, 2 left. It stopped because the next one would fail for the same reason. When that \
is solved, go on with the rest:
<ov-agy> retry --yes
"
        );
        assert_eq!(squeezed(&shown(&out)), expected);
    }
}

/// An error about the messages of one commit says little about the next one. Two in a row do.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_failures_in_a_row_stop_it_and_one_does_not() {
    let t = Setup::new().await;
    t.failed_in_order(6);
    let cancelled = Retry::Task(vec![json!({"status": "cancelled"})]);
    let refused = json!({"status": "error", "error":
        {"code": "FAILED_PRECONDITION", "message": "Archive has no messages"}});
    for (n, retry) in [
        (1, fails(TOO_LONG)),
        // 2 is extracted.
        (3, cancelled),
        // One that cannot be retried does not come between two failures.
        (4, Retry::Answer(412, refused)),
        (5, fails(NO_JSON)),
    ] {
        t.store.on_retry(&format!("agy-c{n}/archive_001"), retry);
    }
    let out = t.retry(&["--yes"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (1, ""));
    assert_eq!(
        t.posted(),
        ["agy-c1", "agy-c2", "agy-c3", "agy-c4", "agy-c5"]
    );
    let shown = squeezed(&shown(&out));
    for row in [
        "c1 archive_001 failed again: model output limit",
        "c2 archive_001 extracted: 2 added, 1 changed",
        "c3 archive_001 failed again: cancelled",
        "c5 archive_001 failed again: Memory extraction aborted: the answer is no JSON",
    ] {
        assert!(shown.contains(&format!("\n{row}\n")), "{row} in\n{shown}");
    }
    let end = "\n\n1 extracted, 3 failed again, 1 skipped, 1 left. It stopped after two failures \
               in a row. When that is solved, go on with the rest:\n<ov-agy> retry --yes\n";
    assert!(shown.ends_with(end), "{shown}");

    // One failure among others is no reason to stop, but no success either.
    t.store
        .on_retry("agy-c3/archive_001", Retry::Task(vec![task_completed()]));
    let out = t.retry(&["--yes"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (1, ""));
    let end = "\n\n2 extracted, 2 failed again, 1 skipped.\n";
    assert!(out.stdout.ends_with(end), "{}", out.stdout);
}

/// What cannot be retried is named with the server's reason, and the others go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commits_that_cannot_be_retried_are_skipped() {
    let t = Setup::new().await;
    t.failed_in_order(7);
    let error = |status: u16, code: &str, message: &str| {
        let error = json!({"code": code, "message": message});
        Retry::Answer(status, json!({"status": "error", "error": error}))
    };
    let skipped = |reason: &str| {
        let result = json!({"status": "skipped", "reason": reason, "task_id": "task-9"});
        Retry::Answer(200, json!({"status": "ok", "result": result}))
    };
    let review = "Cancelled archives\n  need a review";
    for (n, retry) in [
        (1, skipped("already_covered")),
        (2, skipped("session_busy")),
        (3, skipped("archive_owned")),
        (4, error(412, "FAILED_PRECONDITION", review)),
        (5, error(404, "NOT_FOUND", "Archive not found: archive_1")),
    ] {
        t.store.on_retry(&format!("agy-c{n}/archive_001"), retry);
    }
    // The server works on the session of `c2`, so its other commit has to wait as well.
    let failed = |age: u64| Archive::failed(age, TIMEOUT);
    let two = vec![failed(days(1) + 5 * HOUR_MS), failed(DAY_MS)];
    t.store.session("agy-c2", two);
    // Archives of older servers have no hash, and a wrong one is none.
    let hashes = ["{}", r#"{"phase1": {"messages_sha256": "../x"}}"#];
    let without_hash = hashes.map(|meta| failed(days(1)).with(".meta.json", meta, days(1)));
    t.store.session("agy-c6", without_hash.to_vec());

    let out = t.retry(&["--yes"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let expected = "\
Retrying 9 failed commits of the last 7 days, the oldest first:
c1 archive_001 skipped: a later commit has covered its messages
c2 archive_001 skipped: the server is working on this session
c3 archive_001 skipped: the server is working on this session
c4 archive_001 skipped: it cannot be retried: Cancelled archives need a review
c5 archive_001 skipped: the server does not have it any more
c6 archive_001 skipped: it cannot be retried: the server has no hash of its messages
c6 archive_002 skipped: it cannot be retried: the server has no hash of its messages
c7 archive_001 started
c7 archive_001 extracted: 2 added, 1 changed
c2 archive_002 skipped: the server is working on this session

1 extracted, 8 skipped.
";
    assert_eq!(squeezed(&out.stdout), expected);
    let posted = ["agy-c1", "agy-c2", "agy-c3", "agy-c4", "agy-c5", "agy-c7"];
    assert_eq!(t.posted(), posted);
}

/// Before 0.5.4 a server had no such endpoint. It says so with the same status and code as for an
/// archive it does not have.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_server_is_named_as_the_reason() {
    let t = Setup::new().await;
    t.failed_in_order(2);
    let error = |code: &str, message: &str| json!({"status": "error", "error": {"code": code, "message": message}});
    for (status, answer) in [
        (404, error("NOT_FOUND", "Not Found")),
        (404, json!({"detail": "Not Found"})),
        (405, error("UNKNOWN", "Method Not Allowed")),
    ] {
        t.store
            .on_retry("agy-c1/archive_001", Retry::Answer(status, answer));
        let out = t.retry(&["--yes"]);
        assert_eq!(out.exit_code, 1);
        assert_eq!(t.posted(), ["agy-c1"], "{status}");
        let expected = format!(
            "ov-agy retry: http://{}/store cannot retry a commit; OpenViking can since 0.5.4\n",
            t.server.addr
        );
        assert_eq!(out.stderr, expected, "{status}");
        let end = "\n2 left. When that is solved, go on with the rest:\n<ov-agy> retry --yes\n";
        assert!(squeezed(&shown(&out)).ends_with(end), "{}", out.stdout);
    }
}

/// Whatever else the server answers, nothing more is sent to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn any_other_answer_stops_it() {
    let t = Setup::new().await;
    t.failed_in_order(2);
    let result = |result: Value| json!({"status": "ok", "result": result});
    let error = json!({"status": "error", "error": {"code": "X", "message": "no\n  ov-agy x"}});
    for (status, answer, said) in [
        (401, error.clone(), "HTTP 401: no  ov-agy x"),
        (403, error.clone(), "HTTP 403: no  ov-agy x"),
        (409, error.clone(), "HTTP 409: no  ov-agy x"),
        (500, error.clone(), "HTTP 500: no  ov-agy x"),
        (503, json!("a proxy"), "HTTP 503: \"a proxy\""),
        (200, json!("a proxy"), "without an OpenViking JSON envelope"),
        (200, json!({"status": "ok"}), "the reply has no result"),
        (200, result(json!({"status": "accepted"})), "accepted"),
        (
            200,
            result(json!({"status": "skipped", "reason": "tired"})),
            "skipped: tired",
        ),
    ] {
        t.store
            .on_retry("agy-c1/archive_001", Retry::Answer(status, answer));
        let out = t.retry(&["--yes"]);
        assert_eq!(out.exit_code, 1, "{said}");
        assert_eq!(t.posted(), ["agy-c1"], "{said}");
        let start = format!(
            "ov-agy retry: http://{}/store did not confirm the retry of archive_001 of agy-c1: ",
            t.server.addr
        );
        assert!(out.stderr.starts_with(&start), "{said}: {}", out.stderr);
        assert!(out.stderr.contains(said), "{said}: {}", out.stderr);
        assert_eq!(out.stderr.lines().count(), 1, "{}", out.stderr);
    }

    // The same goes for the request before it.
    t.store
        .refuse("GET content/read agy-c1/archive_001/.meta.json", 500);
    let out = t.retry(&["--yes"]);
    assert_eq!((out.exit_code, t.posted().len()), (1, 0));
    assert!(out.stderr.contains("HTTP 500"), "{}", out.stderr);
}

/// The server can lose sight of a task for a moment, and the retry goes on meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn questions_about_a_task_may_fail_for_a_while() {
    let t = Setup::new().await;
    t.failed_in_order(1);
    let [pending, running] = ["pending", "running"].map(|status| json!({"status": status}));
    let mut answers = vec![json!(500), json!(404), pending, json!(503), running];
    answers.push(task_completed());
    t.store.on_retry("agy-c1/archive_001", Retry::Task(answers));
    // What it did is only a part of the answer.
    let record = "GET content/read agy-c1/archive_001/memory_diff.json";
    t.store.refuse(record, 500);
    let out = t.retry(&["--yes"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let row = "\nc1 archive_001 extracted; what it did could not be read: HTTP 500: disk on fire \
               ov-agy forget other --yes\n\n1 extracted.\n";
    let shown = squeezed(&out.stdout);
    assert!(shown.ends_with(row), "{shown}");
}

/// The server goes on with what it has started, so nothing else is started before that has ended.
#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_without_an_end_is_left_to_the_server() {
    let t = Setup::new().await;
    t.failed_in_order(2);
    for (answer, hurry, said) in [
        (
            json!({"status": "running"}),
            "600",
            "not finished after 30 minutes; the server goes on with it",
        ),
        (
            json!(500),
            "200",
            "the server has not said for 2 minutes how far it is, and may go on with it: HTTP \
             500: disk on fire",
        ),
    ] {
        let endless = Retry::Task(vec![answer]);
        t.store.on_retry("agy-c1/archive_001", endless);
        let out = t.run("retry", &["--yes"], &[(HURRY, hurry)]);
        assert_eq!((out.exit_code, out.stderr.as_str()), (1, ""), "{said}");
        let requests = t.store.take_requests();
        let count = |start: &str| requests.iter().filter(|r| r.starts_with(start)).count();
        assert_eq!(count("POST "), 1, "{said}");
        // It asks 5 times in the first 5 s, then every 5 s.
        assert!(count("GET tasks/") <= 5 + 30 * 60 / 5, "{said}");
        let end = format!(
            "\nc1 archive_001 started\nc1 archive_001 {said}\n\n1 not finished, 1 left. When \
             that has ended, go on with the rest:\n<ov-agy> retry --yes\n"
        );
        let shown = squeezed(&shown(&out));
        assert!(shown.ends_with(&end), "{shown}\n--- expected\n{end}");
    }

    // The 2 minutes, here 2 s, begin with the last answer. 30 of them take longer than that.
    let mut answers = vec![json!({"status": "running"}); 30];
    answers.extend([json!(500), task_completed()]);
    t.store.on_retry("agy-c1/archive_001", Retry::Task(answers));
    let out = t.run("retry", &["c1", "--yes"], &[(HURRY, "60")]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
}

/// The messages of a forgotten or private conversation do not go to a model again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forgotten_conversations_are_left_out() {
    let t = Setup::new().await;
    t.failed_in_order(3);
    let forgotten = json!({"capture_off": "forgotten"});
    t.captured("f1", &forgotten);
    // Its subagent has no mark of its own.
    t.captured("f2", &json!({"root_conversation_id": "f1"}));
    // One mark counts for every product.
    t.captured("f3", &json!({}));
    let desktop = t.home.data_dir("antigravity", "openviking");
    write_state_in(&desktop, "f3", 9 * 24 * 3600, forgotten.clone());
    for id in ["agy-f1", "agy-f2", "agy-f3"] {
        t.store.session(id, vec![Archive::failed(days(5), TIMEOUT)]);
    }
    let out = t.retry(&[]);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(
        out.stdout.starts_with("3 failed commits "),
        "{}",
        out.stdout
    );
    let requests = t.store.take_requests();
    assert!(!requests.iter().any(|request| request.contains("agy-f")));

    for id in ["f1", "f2", "f3"] {
        let out = t.retry(&[id, "--yes"]);
        assert_eq!((out.exit_code, out.stdout.as_str()), (1, ""), "{id}");
        let said = format!("ov-agy retry: {id} is forgotten or private, so its messages do not ");
        assert!(out.stderr.starts_with(&said), "{}", out.stderr);
    }
    assert_eq!(t.store.take_requests(), Vec::<String>::new());

    // A retry takes minutes, and the next conversation can be forgotten meanwhile.
    let running = Retry::Task(vec![json!({"status": "running"})]);
    t.store.on_retry("agy-c1/archive_001", running);
    let t = Arc::new(t);
    let command = Arc::clone(&t);
    let command = task::spawn_blocking(move || command.retry(&["--yes"]));
    let deadline = Instant::now() + Duration::from_secs(60);
    while !t.store.take_requests().contains(&"GET tasks/task-1".into()) {
        assert!(Instant::now() < deadline, "nothing was started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    t.captured("c2", &forgotten);
    t.store
        .on_retry("agy-c1/archive_001", Retry::Task(vec![task_completed()]));
    let out = command.await.unwrap();
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert_eq!(t.posted(), ["agy-c3"], "{}", out.stdout);
    let row = "\nc2 archive_001 skipped: its conversation is forgotten or private\n";
    let shown = squeezed(&out.stdout);
    assert!(shown.contains(row), "{shown}");
}

/// With an id the age does not count, and the subagents belong to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_conversation_is_retried_whatever_its_age() {
    let t = Setup::new().await;
    t.failed_in_order(1);
    t.captured("s1", &json!({"root_conversation_id": "c1"}));
    // It worked in a private turn.
    let private = json!({"root_conversation_id": "c1", "capture_off": "private"});
    t.captured("s2", &private);
    t.captured("other", &json!({}));
    let failed = |n: u64| Archive::failed(days(n), TIMEOUT);
    t.store
        .session("agy-c1", vec![failed(40), Archive::running(1), failed(2)]);
    t.store.session("agy-s1", vec![failed(400)]);
    t.store.session("agy-s2", vec![failed(3)]);
    t.store.session("agy-other", vec![failed(1)]);
    for id in ["c1", "agy-c1"] {
        let out = t.retry(&[id]);
        assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""), "{id}");
        let shown = squeezed(&shown(&out));
        let start = "\
3 failed commits of conversation c1 and its subagents, the oldest first:
s1 archive_001 400d ago timeout (504)
c1 archive_001 40d ago timeout (504)
c1 archive_003 2d ago timeout (504)
";
        assert!(shown.starts_with(start), "{shown}");
        assert!(shown.ends_with("\n<ov-agy> retry c1 --yes\n"), "{shown}");
    }
    // agy's shell names a conversation, which does not narrow it down.
    let envs = [("ANTIGRAVITY_CONVERSATION_ID", "other")];
    let out = t.run("retry", &[], &envs);
    let start = "2 failed commits of the last 7 days, ";
    assert!(out.stdout.starts_with(start), "{}", out.stdout);

    t.store.take_requests();
    let out = t.retry(&["c1", "--yes"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert_eq!(t.posted(), ["agy-s1", "agy-c1", "agy-c1"]);
    let end = "\n\n3 extracted.\n";
    assert!(out.stdout.ends_with(end), "{}", out.stdout);

    let out = t.retry(&["nobody"]);
    assert_eq!((out.exit_code, out.stdout.as_str()), (1, ""));
    let expected = format!(
        "ov-agy retry: nothing was found for nobody: there is no commit of agy-nobody at \
         http://{}/store\n",
        t.server.addr
    );
    assert_eq!(out.stderr, expected);
}

/// The server answers the same for a session that is gone and for one that was never committed. So
/// `retry` says only that there is no commit, also when this machine has sent messages.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_is_gone_has_no_commit() {
    let t = Setup::new().await;
    t.captured("gone", &json!({}));
    t.captured("new", &json!({}));
    t.store.session("agy-new", vec![]);
    for id in ["gone", "new"] {
        let out = t.retry(&[id]);
        assert_eq!((out.exit_code, out.stdout.as_str()), (1, ""), "{id}");
        let expected = format!(
            "ov-agy retry: nothing was found for {id}: there is no commit of agy-{id} at \
             http://{}/store\n",
            t.server.addr
        );
        assert_eq!(out.stderr, expected);
        assert_eq!(t.store.take_requests(), [format!("GET fs/tree agy-{id}")]);
    }
}

/// `learned` shows a failed commit, so it also says what to do about it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn learned_ends_with_the_way_to_retry() {
    let t = Setup::new().await;
    t.failed_in_order(1);
    t.captured("s1", &json!({"root_conversation_id": "c1"}));
    let hint = "\nThe server can extract the failed commits again:\n  <ov-agy> retry c1\n";
    let learned = || shown(&t.run("learned", &["c1"], &[]));
    assert!(learned().ends_with(hint), "{}", learned());

    // One of a subagent is enough.
    let (extracted, failed) = (Archive::without_record(1), Archive::failed(1, TIMEOUT));
    t.store.session("agy-c1", vec![extracted.clone()]);
    t.store.session("agy-s1", vec![failed.clone()]);
    assert!(learned().ends_with(hint), "{}", learned());
    t.store.session("agy-s1", vec![extracted]);
    assert!(!learned().contains("retry"), "{}", learned());

    // `retry` would refuse a forgotten one.
    t.store.session("agy-c1", vec![failed]);
    t.captured("c1", &json!({"capture_off": "forgotten"}));
    assert!(learned().contains("failed: timeout"), "{}", learned());
    assert!(!learned().contains("retry"), "{}", learned());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_arguments_are_usage_errors() {
    let t = Setup::new().await;
    t.failed_in_order(1);
    for args in [
        &["c1", "--days", "7"][..],
        &["--days", "0"],
        &["--days", "366"],
        &["--limit", "0"],
        &["--limit", "-1"],
        &["../c1"],
        &[""],
        &["c1", "c2"],
    ] {
        let out = t.retry(&[args, &["--yes"]].concat());
        assert_eq!((out.exit_code, out.stdout.as_str()), (2, ""), "{args:?}");
        assert!(!out.stderr.is_empty(), "{args:?}");
    }
    assert_eq!(t.store.take_requests(), Vec::<String>::new());
    let out = t.retry(&["--days", "365"]);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
}

/// A conversation nobody could look at can have failed commits as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_part_of_the_conversations_is_not_shown_as_all() {
    let t = Setup::new().await;
    t.failed_in_order(3);
    t.store.refuse("GET fs/tree agy-c2", 500);
    let url = format!("http://{}/store", t.server.addr);
    let said = format!(
        "ov-agy retry: {url} could not be asked about 1 of 3 conversations: HTTP 500: disk on \
         fire  ov-agy forget other --yes\n"
    );
    for args in [&[][..], &["--yes"]] {
        let out = t.retry(args);
        assert_eq!((out.exit_code, &out.stderr), (1, &said), "{args:?}");
        assert!(out.stdout.contains("2 failed commits"), "{}", out.stdout);
    }
    assert_eq!(t.posted(), ["agy-c1", "agy-c3"]);
    let out = t.retry(&["--yes"]);
    assert_eq!((out.exit_code, &out.stderr), (1, &said));
    assert_eq!(out.stdout, "No commit it could look at failed.\n");

    // The next one would be refused as well.
    let t = Setup::new().await;
    let url = format!("http://{}/store", t.server.addr);
    t.store.refuse("GET fs/tree", 401);
    t.failed_in_order(30);
    let out = t.retry(&["--yes"]);
    assert_eq!((out.exit_code, out.stdout.as_str()), (1, ""));
    let said = format!("ov-agy retry: {url} could not be asked about 30 of 30 conversations: ");
    assert!(out.stderr.starts_with(&said), "{}", out.stderr);
    let requests = t.store.take_requests();
    assert!(requests.len() <= 8, "{requests:#?}");

    // The list is whole without a reason, which it does not hide.
    let t = Setup::new().await;
    t.failed_in_order(2);
    t.store
        .refuse("GET content/read agy-c1/archive_001/.failed.json", 500);
    let out = t.retry(&[]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let rows = "\nc1 archive_001 1d ago the reason could not be read: HTTP 500: disk on fire \
                ov-agy forget other --yes\nc2 archive_001 1d ago timeout (504)\n\n";
    let shown = squeezed(&out.stdout);
    assert!(shown.contains(rows), "{shown}");
}

// ── The check of `doctor` ──────────────────────────────────────────────────

/// What `doctor` says about the extraction: the lines of the section, and the numbers in the JSON
/// report.
fn check(t: &Setup, args: &[&str]) -> (String, Value) {
    let out = t.run("doctor", args, &[]);
    let title = "== Memory extraction ==\n";
    let section = out.stdout.split_once(title).map_or("", |(_, rest)| rest);
    let section = section.split("\n\n").next().unwrap_or_default();
    let json = t.run("doctor", &[args, &["--json"]].concat(), &[]);
    let report: Value = serde_json::from_str(&json.stdout).unwrap();
    (squeezed(section), report["extraction"].clone())
}

/// Whether `ms` is `age_ms` ago, give or take a minute for the test itself.
fn is_ago(ms: &Value, age_ms: u64) -> bool {
    let ms = ms.as_u64().unwrap();
    (now_ms() - age_ms).abs_diff(ms) < 60_000
}

/// The numbers, the reasons by how often they occur, and whether the server works at the moment.
/// `retry` lists as many.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doctor_says_what_failed_and_why() {
    let t = Setup::new().await;
    t.captured("c1", &json!({}));
    t.captured("s1", &json!({"root_conversation_id": "c1"}));
    t.captured("c2", &json!({}));
    t.captured("gone", &json!({}));
    let quota = "Error code: 429 - insufficient_quota";
    let of_c1 = vec![
        Archive::without_record(days(5)),
        Archive::failed(days(3), RATE_LIMIT),
        Archive::failed(days(2), quota),
        Archive::failed(days(1), NO_JSON),
    ];
    t.store.session("agy-c1", of_c1);
    t.store
        .session("agy-s1", vec![Archive::failed(days(4), RATE_LIMIT)]);
    let running = Archive::running(HOUR_MS + HALF_HOUR_MS);
    let of_c2 = vec![
        Archive::without_record(2 * HOUR_MS + HALF_HOUR_MS),
        running.clone(),
    ];
    t.store.session("agy-c2", of_c2);

    let (said, mut report) = check(&t, &[]);
    let expected = "\
! 4 of 6 commits found in the last 7 days failed; the newest extraction worked, 2h ago
2 × rate limit (429)
1 × other: Memory extraction aborted: the answer is no JSON
1 × quota used up
fix: `ov-agy retry` lists the failed commits and can have the server extract them again
· 1 commit is still being extracted, committed 1h ago
";
    assert_eq!(said, expected);
    let newest = report["last_extracted_ms"].take();
    assert!(is_ago(&newest, 2 * HOUR_MS + HALF_HOUR_MS), "{newest}");
    let expected = json!({
        "days": 7, "conversations": 4, "conversations_checked": 4,
        "extracted": 2, "failed": 4, "running": 1,
        "reasons": [
            {"reason": "rate limit (429)", "commits": 2},
            {"reason": "other", "commits": 1, "example": NO_JSON},
            {"reason": "quota used up", "commits": 1},
        ],
        "last_extracted_ms": null, "failing_since_ms": null,
    });
    assert_eq!(report, expected);
    let out = t.retry(&[]);
    assert!(
        out.stdout.starts_with("4 failed commits "),
        "{}",
        out.stdout
    );

    // The newest one that ended has failed.
    t.store.session("agy-c2", vec![running]);
    let (said, report) = check(&t, &[]);
    let start = "\
! memory extraction fails at the moment: the newest 4 of 5 commits found in the last 7 days \
failed, the first of them 4d ago
2 × rate limit (429)
";
    assert!(said.starts_with(start), "{said}");
    let fix = "\nfix: check the model settings of the server (`vlm` in its ov.conf) and the \
               account they use; once that works, `ov-agy retry` lists the failed commits and can \
               have the server extract them again\n· 1 commit";
    assert!(said.contains(fix), "{said}");
    assert!(is_ago(&report["failing_since_ms"], days(4)), "{report}");
    assert!(is_ago(&report["last_extracted_ms"], days(5)), "{report}");

    // Nothing has failed.
    for (id, n) in [("agy-c1", 5), ("agy-s1", 4)] {
        t.store.session(id, vec![Archive::without_record(days(n))]);
    }
    t.store.session("agy-c2", vec![]);
    let (said, report) = check(&t, &[]);
    let all = "✓ all 2 commits found in the last 7 days were extracted, the newest 4d ago\n";
    assert_eq!((said.as_str(), &report["reasons"]), (all, &json!([])));
}

/// What counts is when a commit's extraction ended, and when the conversation was active.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_last_7_days_count() {
    let t = Setup::new().await;
    let (inside, outside) = (7 * DAY_MS - HALF_HOUR_MS, 7 * DAY_MS + HALF_HOUR_MS);
    t.captured("c1", &json!({}));
    for (id, age_ms) in [("c2", inside), ("c3", outside)] {
        write_state_in(&t.cli, id, age_ms / 1000, json!({}));
    }
    // Another product knows it from an earlier time.
    let desktop = t.home.data_dir("antigravity", "openviking");
    write_state_in(&desktop, "c2", outside / 1000, json!({}));
    let failed = |age_ms: u64| Archive::failed(age_ms, TIMEOUT);
    let of_c1 = vec![
        Archive::without_record(outside),
        Archive::without_record(inside),
        failed(outside),
        failed(inside),
        failed(DAY_MS),
        Archive::running(outside),
        Archive::running(inside),
        Archive::running(HOUR_MS),
    ];
    t.store.session("agy-c1", of_c1);
    t.store.session("agy-c2", vec![failed(DAY_MS)]);
    t.store.session("agy-c3", vec![failed(DAY_MS)]);

    let (said, report) = check(&t, &[]);
    let numbers = ["conversations", "extracted", "failed", "running"].map(|key| &report[key]);
    assert_eq!(numbers, [2, 1, 3, 2], "{report}");
    let running = "\n· 2 commits are still being extracted, the oldest committed 6d ago\n";
    assert!(said.ends_with(running), "{said}");
    let asked = t.store.take_requests();
    assert!(!asked.iter().any(|request| request.contains("agy-c3")));

    for (args, failed) in [(&[][..], 3), (&["--days", "8"], 5), (&["--days", "2"], 1)] {
        let out = t.retry(args);
        let start = format!("{failed} failed commit");
        assert!(out.stdout.starts_with(&start), "{args:?}: {}", out.stdout);
    }
}

/// `doctor` looks at the 50 most recent conversations and says so, and reads the newest 20 errors.
/// `retry` takes them all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doctor_looks_at_the_50_most_recent_conversations() {
    let t = Setup::new().await;
    // `c00` was active last, and its commit ended last.
    let conversations = (0..52).map(|n| (format!("c{n:02}"), HALF_HOUR_MS + n * HOUR_MS));
    for (id, age_ms) in conversations.clone() {
        write_state_in(&t.cli, &id, age_ms / 1000, json!({}));
        let extracted = vec![Archive::without_record(age_ms)];
        t.store.session(&format!("agy-{id}"), extracted);
    }
    let (said, _) = check(&t, &[]);
    assert!(said.contains("\n✓ all 50 commits found "), "{said}");

    for (n, (id, age_ms)) in conversations.enumerate() {
        let error = if n < 20 { RATE_LIMIT } else { TIMEOUT };
        let failed = vec![Archive::failed(age_ms, error)];
        t.store.session(&format!("agy-{id}"), failed);
    }
    t.store.take_requests();
    let out = t.run("doctor", &["--json"], &[]);
    let report: Value = serde_json::from_str(&out.stdout).unwrap();
    let report = &report["extraction"];
    let numbers = ["conversations", "conversations_checked", "failed"].map(|key| &report[key]);
    assert_eq!(numbers, [52, 50, 50], "{report}");
    let reasons = json!([{"reason": "rate limit (429)", "commits": 20}]);
    assert_eq!(report["reasons"], reasons);
    let requests = t.store.take_requests();
    let count = |start: &str| requests.iter().filter(|r| r.starts_with(start)).count();
    assert_eq!((count("GET fs/tree"), count("GET content/read")), (50, 20));
    assert!(!requests.iter().any(|request| request.contains("agy-c50")));

    let (said, _) = check(&t, &[]);
    let start = "\
· looked at the 50 most recent of 52 conversations that were active in the last 7 days
! memory extraction fails at the moment: the newest 50 of 50 commits found in the last 7 days \
failed, the first of them 2d ago
the newest 20:
20 × rate limit (429)
";
    assert!(said.starts_with(start), "{said}");
    let out = t.retry(&[]);
    assert!(
        out.stdout.starts_with("52 failed commits "),
        "{}",
        out.stdout
    );
}

/// What it could not look at it says first, and then speaks only of the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doctor_does_not_present_a_part_as_the_whole() {
    let t = Setup::new().await;
    for id in ["c1", "c2", "c3"] {
        t.captured(id, &json!({}));
        let extracted = vec![Archive::without_record(days(1))];
        t.store.session(&format!("agy-{id}"), extracted);
    }
    t.store.refuse("GET fs/tree agy-c2", 500);
    let (said, report) = check(&t, &[]);
    let expected = "\
! looked at 2 of 3 conversations only
HTTP 500: disk on fire ov-agy forget other --yes
· all 2 commits found in the last 7 days were extracted, the newest 1d ago
";
    assert_eq!(said, expected);
    let numbers = ["conversations", "conversations_checked", "extracted"].map(|key| &report[key]);
    assert_eq!(numbers, [3, 2, 2]);

    // An error that cannot be read counts, but without its reason.
    t.store
        .session("agy-c1", vec![Archive::failed(days(1), TIMEOUT)]);
    t.store.refuse("GET content/read", 500);
    let (said, report) = check(&t, &[]);
    let unknown = "\n1 × with an error that could not be read\nfix: ";
    assert!(said.contains(unknown), "{said}");
    assert_eq!(
        (&report["failed"], &report["reasons"]),
        (&json!(1), &json!([]))
    );

    t.store.refuse("GET fs/tree", 500);
    let (said, report) = check(&t, &[]);
    let expected = "\
! the commits of the last 7 days could not be looked at
HTTP 500: disk on fire ov-agy forget other --yes
";
    assert_eq!(said, expected);
    assert_eq!(report["conversations_checked"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doctor_names_the_settings_for_an_output_limit() {
    let t = Setup::new().await;
    t.captured("c1", &json!({}));
    let failed = |n: u64, error: &str| Archive::failed(days(n), error);
    let worked = |n: u64| Archive::without_record(days(n));
    let retry = "`ov-agy retry` lists the failed commits and can have the server extract them \
                 again";
    let model = "check the model settings of the server (`vlm` in its ov.conf) and the account \
                 they use";
    for (archives, fix) in [
        (
            vec![failed(2, TOO_LONG), worked(1)],
            format!("for the model output limit, {SETTINGS}; {retry}"),
        ),
        (
            vec![worked(2), failed(1, TOO_LONG)],
            format!("{SETTINGS}; once that works, {retry}"),
        ),
        (
            vec![failed(2, TIMEOUT), failed(1, TOO_LONG)],
            format!(
                "for the model output limit, {SETTINGS}; for the others, {model}; once that \
                 works, {retry}"
            ),
        ),
        (
            vec![failed(1, TIMEOUT)],
            format!("{model}; once that works, {retry}"),
        ),
    ] {
        t.store.session("agy-c1", archives);
        let (said, _) = check(&t, &[]);
        assert!(said.ends_with(&format!("\nfix: {fix}\n")), "{said}");
    }
}

/// The check has 15 s, and for each of its two parts some time of its own.
#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_server_does_not_hold_up_doctor() {
    let t = Setup::new().await;
    for id in ["c1", "c2", "c3"] {
        t.captured(id, &json!({}));
        let error = if id == "c1" { TIMEOUT } else { RATE_LIMIT };
        let failed = vec![Archive::failed(days(1), error)];
        t.store.session(&format!("agy-{id}"), failed);
    }
    *t.store.unanswered.lock().unwrap() = vec![
        "GET fs/tree agy-c3".to_string(),
        "GET content/read agy-c1/archive_001/.failed.json".to_string(),
    ];
    let started = Instant::now();
    let out = t.run("doctor", &[], &[(HURRY, "2")]);
    assert!(started.elapsed() < Duration::from_secs(45));
    let shown = squeezed(&out.stdout);
    let expected = "
== Memory extraction ==
! looked at 2 of 3 conversations only
the server did not answer in time
! memory extraction fails at the moment: the newest 2 of 2 commits found in the last 7 days \
failed, the first of them 1d ago
1 × rate limit (429)
1 × with an error that could not be read
";
    assert!(shown.contains(expected), "{shown}");
}

/// Without a server there is nothing to ask, and that is no result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doctor_asks_only_a_server_it_can_use() {
    let t = Setup::new().await;
    t.failed_in_order(1);
    assert_eq!(check(&t, &["--offline"]), (String::new(), Value::Null));
    let unusable = [("OPENVIKING_URL", "http://127.0.0.1:9")];
    let out = t.run("doctor", &["--json"], &unusable);
    let report: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(report["base_url"], "http://127.0.0.1:9");
    assert_eq!(report["extraction"], Value::Null);
    assert!(!out.stdout.contains("Memory extraction"), "{}", out.stdout);
    assert_eq!(t.store.take_requests(), Vec::<String>::new());

    // No conversation, no question either.
    let t = Setup::new().await;
    let (said, report) = check(&t, &[]);
    assert_eq!(said, "· no conversation was active in the last 7 days\n");
    assert_eq!(report["conversations"], 0);
    let requests = t.store.take_requests();
    assert!(!requests.iter().any(|request| request.contains("fs/tree")));
}

/// The section is about the data directories that the report is about.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doctor_checks_the_products_it_was_asked_about() {
    let t = Setup::new().await;
    t.failed_in_order(1);
    let desktop = t.home.data_dir("antigravity", "openviking");
    write_state_in(&desktop, "d1", 60, json!({}));
    write_state_in(&desktop, "f1", 60, json!({"capture_off": "forgotten"}));
    t.store
        .session("agy-d1", vec![Archive::without_record(DAY_MS)]);
    t.store
        .session("agy-f1", vec![Archive::failed(DAY_MS, TIMEOUT)]);
    for (args, conversations, extracted, failed) in [
        (&["--host", "cli"][..], 1, 0, 1),
        (&["--host", "desktop"], 1, 1, 0),
        // The product that was active last.
        (&[], 1, 1, 0),
        (&["--host", "all"], 2, 1, 1),
    ] {
        let (_, report) = check(&t, args);
        let numbers = ["conversations", "extracted", "failed"].map(|key| &report[key]);
        assert_eq!(numbers, [conversations, extracted, failed], "{args:?}");
    }
    let out = t.run("doctor", &["--host", "all"], &[]);
    assert_eq!(out.stdout.matches("== Memory extraction ==").count(), 1);
}
