//! agy can start the hook of a model call before the last steps are in the transcript.

use super::private_turns::{answer, system, user, Plugin};
use super::*;

/// Runs the first model call after `written`, and adds `late` to the transcript once the hook
/// waits for it.
fn first_call(plugin: &Plugin, id: &str, written: &[Value], late: &Value) -> String {
    let path = plugin.transcript(id, written);
    let log = plugin.temp.path().join(format!("{id}.log"));
    let input = json!({"lastUserInput": "Fix the build", "invocationNum": 0,
        "initialNumSteps": written.len() + 1});
    let envs = [
        ("OPENVIKING_DEBUG", "1"),
        ("OPENVIKING_DEBUG_LOG", log.to_str().unwrap()),
    ];
    thread::scope(|scope| {
        let hook = scope.spawn(|| plugin.hook("pre-invocation", id, &input, &envs));
        let waits = || fs::read_to_string(&log).is_ok_and(|log| log.contains("transcript_behind"));
        while !hook.is_finished() && !waits() {
            thread::sleep(Duration::from_millis(2));
        }
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(format!("{late}\n").as_bytes()).unwrap();
        hook.join().unwrap()
    })
}

/// Without its own record, a message that repeats the one before looks like a wake-up by a
/// finished background task, which gets no recall.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_message_is_recalled_for() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let written = [user(0, "Fix the build"), answer(1, "Fixed")];

    let out = first_call(&plugin, "woken", &written, &system(2, "task finished"));
    assert_eq!(out, "{}", "the message was answered before");
    assert_eq!(mock.search_hits.load(Ordering::SeqCst), 0);

    // A loaded machine can take longer to write the record than the hook waits, so there are
    // several tries.
    for n in 0..20 {
        let id = format!("again-{n}");
        let out = first_call(&plugin, &id, &written, &user(2, "Fix the build"));
        if out != "{}" {
            assert!(out.contains("Recalled note for: Fix the build"), "{out}");
            assert_eq!(plugin.state(&id)["recall_turn"], 2);
            return;
        }
    }
    panic!("no try was recalled for");
}

/// The hook goes on without the record after a moment. The source line after the answer still
/// belongs to the new message, not to the one before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_source_line_finds_a_recall_that_came_before_its_message() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let mut records = vec![user(0, "Hello"), answer(1, "Hi")];
    plugin.transcript("c", &records);
    let input = json!({"lastUserInput": "Fix the build", "initialNumSteps": 3,
        "invocationNum": 0});
    let out = plugin.hook("pre-invocation", "c", &input, &[]);
    assert!(out.contains("Recalled note for: Fix the build"), "{out}");

    records.extend([user(2, "Fix the build"), answer(3, "Fixed")]);
    plugin.transcript("c", &records);
    let line = plugin.hook("post-invocation", "c", &json!({}), &[]);
    assert!(line.contains("OpenViking · 1 source"), "{line}");
}
