//! A conversation whose state says `capture_off` must never reach the server again, and nothing
//! may promise the model a record of a conversation that is not captured.

use super::*;

/// The worker sends nothing of such a conversation, on a Stop or on a commit, but it still
/// replays what other conversations left in the shared offline queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_worker_skips_the_conversation_and_still_replays_the_queue() {
    let mock = Arc::new(MockServerState::default());
    mock.fail_messages_503.store(true, Ordering::SeqCst);
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    let transcript = temp.path().join("transcript.jsonl");
    write_transcript(
        &transcript,
        &[
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"Where do the backups live?"}),
        ],
    );
    write_state(
        &paths,
        "quiet",
        json!({"capture_off": "forgotten", "uncommitted_turns": 1}),
    );
    let envs = worker_envs(temp.path(), &paths);
    let transcript = transcript.display().to_string();
    let cwd = temp.path().display().to_string();
    let worker = |id: &str, more: &[&str]| {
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
        let out = run_with(&args, &envs);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
    };

    worker("loud", &[]);
    let nothing: [String; 0] = [];
    assert_eq!(captured_sessions(&mock), nothing, "loud's turn is queued");
    mock.fail_messages_503.store(false, Ordering::SeqCst);

    worker("quiet", &[]);
    worker("quiet", &["--finalize"]);
    assert_eq!(
        captured_sessions(&mock),
        ["agy-loud"],
        "the queue replays, and nothing of the quiet conversation is sent"
    );
    assert_eq!(*mock.committed_sessions.lock().unwrap(), nothing);
}

/// What the conversation queued while the server was away is dropped once the mark is set, even
/// when another conversation's worker replays the shared queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replay_drops_what_the_conversation_had_queued() {
    let mock = Arc::new(MockServerState::default());
    mock.fail_messages_503.store(true, Ordering::SeqCst);
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    let transcript = temp.path().join("transcript.jsonl");
    write_transcript(
        &transcript,
        &[
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"Where do the backups live?"}),
        ],
    );
    let envs = worker_envs(temp.path(), &paths);
    let transcript = transcript.display().to_string();
    let cwd = temp.path().display().to_string();
    let worker = |id: &str| {
        let args = [
            "worker",
            "--finalize",
            "--conversation-id",
            id,
            "--transcript-path",
            &transcript,
            "--cwd",
            &cwd,
        ];
        let out = run_with(&args, &envs);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
    };

    worker("quiet");
    worker("loud");
    let queue = active_wal_path(&paths.plugin_data);
    let queued = fs::read_to_string(&queue).unwrap();
    let of_quiet: Vec<Value> = queued
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["session_id"] == "agy-quiet")
        .map(|entry| entry["op"].clone())
        .collect();
    assert_eq!(of_quiet, ["add_message", "commit"]);
    write_state(&paths, "quiet", json!({"capture_off": "forgotten"}));
    mock.fail_messages_503.store(false, Ordering::SeqCst);

    worker("loud");
    assert_eq!(captured_sessions(&mock), ["agy-loud"]);
    assert_eq!(*mock.committed_sessions.lock().unwrap(), ["agy-loud"]);
    assert!(!queue.exists(), "nothing stays behind in the queue");
}

/// Recall still runs, since a search stores no text of the conversation. It names no session
/// then: the server creates the session a search names, to remember what it already returned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recall_names_no_session() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    write_state(&paths, "quiet", json!({"capture_off": "forgotten"}));
    let envs = worker_envs(temp.path(), &paths);
    let refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let searched_session = |id: &str| {
        let input = json!({"conversationId": id, "cwd": temp.path(), "invocationNum": 0,
            "lastUserInput": "Where do the nightly backups live?"});
        let out = run_hook_cmd(&["hook", "pre-invocation"], &input.to_string(), &refs);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let body = mock.last_search_body.lock().unwrap().take();
        body.expect("recall searches either way")
            .get("session_id")
            .cloned()
    };
    assert_eq!(searched_session("loud"), Some(json!("agy-loud")));
    assert_eq!(searched_session("quiet"), None);
}

/// The sweep neither commits such a conversation nor drops its state while agy still has the
/// transcript: without the state, resuming it would capture it again from the start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sweep_keeps_the_mark_as_long_as_the_transcript() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    let transcript = temp.path().join("transcript.jsonl");
    write_transcript(
        &transcript,
        &[
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"unread tail"}),
        ],
    );
    let hour = 60 * 60 * 1000;
    let day = 24 * hour;
    let transcript = transcript.display().to_string();
    let deleted = temp.path().join("deleted.jsonl").display().to_string();
    write_state(
        &paths,
        "idle",
        json!({"capture_off": "forgotten", "uncommitted_turns": 2,
            "updated_at_ms": now_ms() - 2 * hour, "transcript_path": transcript}),
    );
    write_state(
        &paths,
        "old",
        json!({"capture_off": "forgotten",
            "updated_at_ms": now_ms() - 40 * day, "transcript_path": transcript}),
    );
    write_state(
        &paths,
        "gone",
        json!({"capture_off": "forgotten", "uncommitted_turns": 1,
            "updated_at_ms": now_ms() - 40 * day, "transcript_path": deleted}),
    );
    write_state(
        &paths,
        "unknown",
        json!({"capture_off": "forgotten", "updated_at_ms": now_ms() - 40 * day}),
    );

    let envs = worker_envs(temp.path(), &paths);
    let cwd = temp.path().display().to_string();
    let out = run_with(&["sweep", "--cwd", &cwd], &envs);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);

    let nothing: [String; 0] = [];
    assert_eq!(captured_sessions(&mock), nothing);
    assert_eq!(*mock.committed_sessions.lock().unwrap(), nothing);
    let kept = |id: &str| {
        paths
            .plugin_data
            .join("state")
            .join(format!("{id}.json"))
            .exists()
    };
    assert!(kept("idle") && kept("old"), "the transcript still exists");
    assert!(!kept("gone"), "nothing is left to capture");
    assert!(kept("unknown"), "agy may still have a transcript");
}

/// After a compaction the model is told that `OpenViking` keeps the full conversation. That is
/// true only while the conversation is captured.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compaction_promises_a_record_only_when_there_is_one() {
    let mock = Arc::new(MockServerState::default());
    *mock.health_version.lock().unwrap() = "v0.5.8".to_string();
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    let transcript = temp.path().join("transcript.jsonl");
    write_transcript(
        &transcript,
        &[
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"Plan the migration"}),
            json!({"step_index":1,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","content":"summary"}),
        ],
    );
    write_state(&paths, "forgotten", json!({"capture_off": "forgotten"}));
    let after_compaction = |id: &str, auto_capture: &str| {
        let input = json!({"conversationId": id, "cwd": temp.path(), "transcriptPath": transcript,
            "invocationNum": 2, "lastUserInput": "continue"});
        let mut envs = worker_envs(temp.path(), &paths);
        for (key, value) in [
            ("OPENVIKING_AUTO_CAPTURE", auto_capture),
            ("OPENVIKING_AUTO_COMMIT_ON_COMPACT", "0"),
        ] {
            envs.push((key.to_string(), value.to_string()));
        }
        let refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let out = run_hook_cmd(&["hook", "pre-invocation"], &input.to_string(), &refs);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        assert!(
            out.stdout.contains("source=\\\"compaction\\\""),
            "the startup block comes back either way: {}",
            out.stdout
        );
        out.stdout.contains("source=\\\"session-history\\\"")
    };
    assert!(after_compaction("captured", "1"));
    assert!(!after_compaction("capture-disabled", "0"));
    assert!(!after_compaction("forgotten", "1"));
}
