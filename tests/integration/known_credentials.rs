//! With `redactSecrets` on, a credential that the conversation revealed before also goes from what
//! is sent later, where nothing next to it says what it is.

use super::private_turns::{answer, assert_sent, call, output, user, Plugin};
use super::*;

const ON: [(&str, &str); 1] = [("OPENVIKING_REDACT_SECRETS", "1")];

/// Each run of the worker sends one batch, usually one turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_later_batch_loses_what_an_earlier_one_revealed() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let public = ["The root password is [REDACTED]", "Noted"];
    for (id, marker, first) in [("public", "", &public[..]), ("private", " #nomem", &[])] {
        let said = format!("The root password is Zx81-Qwerty{marker}");
        let mut records = vec![user(0, &said), answer(1, "Noted")];
        plugin.transcript(id, &records);
        plugin.worker(id, &[], &ON);
        records.extend([
            user(2, "Does Zx81-Qwerty still work?"),
            call(3, "./login.sh Zx81-Qwerty"),
            output(4, "Zx81-Qwerty was accepted"),
        ]);
        plugin.transcript(id, &records);
        plugin.worker(id, &[], &ON);
        let later = [
            "Does [REDACTED:password] still work?",
            "./login.sh [REDACTED:password]",
        ];
        assert_sent(&mock, id, &[first, &later].concat());
        let captured = mock.captured_messages.lock().unwrap();
        assert!(!format!("{captured:?}").contains("Zx81"), "{captured:#?}");
    }
}

/// The turn can end while a command waits for a password, with the model asking the user for it.
/// What it types then is one, whatever it looks like, and so is that word in the user's message.
/// Nothing in there says so when the message arrives, so it is not searched for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_answers_the_password_prompt_of_an_earlier_batch_goes() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let mut records = vec![
        user(0, "Log in to the box"),
        call(1, "ssh root@10.0.0.5"),
        output(2, "root@10.0.0.5's password: "),
        answer(3, "What is the password?"),
    ];
    plugin.transcript("c", &records);
    plugin.worker("c", &[], &ON);

    records.push(user(4, "Try status-42"));
    plugin.transcript("c", &records);
    let input = json!({"lastUserInput": "Try status-42", "initialNumSteps": 5, "invocationNum": 0});
    assert_eq!(plugin.hook("pre-invocation", "c", &input, &ON), "{}");
    assert_eq!(mock.search_hits.load(Ordering::SeqCst), 0);
    assert_ne!(plugin.hook("pre-invocation", "c", &input, &[]), "{}");

    let typed = json!({"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
        {"name":"manage_task","args":{"Action":"send_input","Input":"status-42"}}
    ]});
    records.extend([typed, output(6, "Welcome"), answer(7, "Logged in")]);
    plugin.transcript("c", &records);
    plugin.worker("c", &[], &ON);
    let expected = [
        "Log in to the box",
        "ssh root@10.0.0.5",
        "What is the password?",
        "Try [REDACTED:password]",
        r#""Input":"[REDACTED]""#,
        "Logged in",
    ];
    assert_sent(&mock, "c", &expected);
}

/// A subagent is a conversation of its own. It gets its task from the one it belongs to, whose
/// transcript says what is a password in there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subagent_loses_what_the_main_conversation_revealed() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let task = "The root password is Zx81-Qwerty, let a subagent deploy the shop";
    plugin.transcript("root", &[user(0, task)]);
    let records = [
        user(0, "Deploy the shop as root / Zx81-Qwerty"),
        answer(1, "Zx81-Qwerty was refused"),
    ];
    plugin.transcript("sub", &records);
    plugin.worker("sub", &["--root-conversation-id", "root"], &ON);
    let expected = [
        "Deploy the shop as root / [REDACTED:password]",
        "[REDACTED:password] was refused",
    ];
    assert_sent(&mock, "sub", &expected);
}

/// The search for a prompt leaves the machine as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_recall_query_loses_what_an_earlier_turn_revealed() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let plugin = Plugin::new(&format!("http://{}", server.addr));
    let records = [
        user(0, "The root password is Zx81-Qwerty"),
        answer(1, "Noted"),
        user(2, "Why is Zx81-Qwerty refused now?"),
    ];
    plugin.transcript("c", &records);
    let input = json!({"lastUserInput": "Why is Zx81-Qwerty refused now?", "initialNumSteps": 3,
        "invocationNum": 0});
    for (envs, query) in [
        (&ON[..], "Why is [REDACTED:password] refused now?"),
        (&[], "Why is Zx81-Qwerty refused now?"),
    ] {
        let _ = fs::remove_file(plugin.temp.path().join("plugin-data/state/c.json"));
        plugin.hook("pre-invocation", "c", &input, envs);
        let body = mock.last_search_body.lock().unwrap().take();
        assert_eq!(body.unwrap()["query"], query);
    }
}
