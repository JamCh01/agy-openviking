//! Event tags: the capture worker gives a session the tags that the server then puts on the
//! event memories it extracts from it.

use super::*;

/// One conversation that several capture runs work on.
struct Conversation {
    mock: Arc<MockServerState>,
    server: SpawnedServer,
    temp: TempDir,
    paths: TestConfigPaths,
    records: Vec<Value>,
}

impl Conversation {
    async fn new() -> Self {
        let mock = Arc::new(MockServerState::default());
        let server = spawn_mock_ov_server(mock.clone()).await;
        let temp = TempDir::new().unwrap();
        let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
        Self {
            mock,
            server,
            temp,
            paths,
            records: Vec::new(),
        }
    }

    /// Captures one more message from `workspace` with `OPENVIKING_EVENT_TAGS` set to `tags`,
    /// and returns the session settings the worker sent for it.
    fn capture(&mut self, workspace: &Path, tags: &str) -> Vec<Value> {
        let step = self.records.len();
        self.records.push(
            json!({"step_index":step,"source":"USER_EXPLICIT","type":"USER_INPUT",
            "status":"DONE","content":format!("message {step}")}),
        );
        let transcript = self.temp.path().join("transcript.jsonl");
        write_transcript(&transcript, &self.records);
        let mut envs = worker_envs(self.temp.path(), &self.paths);
        envs.push(("OPENVIKING_EVENT_TAGS".to_string(), tags.to_string()));
        let args = [
            "worker",
            "--conversation-id",
            "c",
            "--transcript-path",
            &transcript.display().to_string(),
            "--cwd",
            &workspace.display().to_string(),
        ];
        let out = run_with(&args, &envs);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        assert_eq!(
            captured_sessions(&self.mock).len(),
            self.records.len(),
            "every run delivers its message"
        );
        let mut configs = self.mock.session_configs.lock().unwrap();
        configs.drain(..).map(|(_, body)| body).collect()
    }

    fn state(&self) -> Value {
        let path = self.paths.plugin_data.join("state/c.json");
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }
}

fn policy() -> Value {
    json!({"pending_token_threshold": 100_000, "message_count_threshold": 0,
        "idle_timeout_seconds": 1_800, "keep_recent_count": 0, "min_commit_interval_seconds": 0})
}

fn with_tags(tags: &[&str]) -> Value {
    json!({"auto_commit_policy": policy(), "memory_extraction_config": {"events": {"tags": tags}}})
}

/// The tags go out with the commit policy, and only when they change. A conversation without
/// tags sends the policy alone; one that loses its tags clears them on the server once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tags_are_sent_when_they_change() {
    let mut conversation = Conversation::new().await;
    let workspace = conversation.temp.path().to_path_buf();
    let steps: [(&str, &[&str], Vec<Value>); 7] = [
        ("", &[], vec![json!({"auto_commit_policy": policy()})]),
        ("", &[], vec![]),
        (
            "project=demo",
            &["project=demo"],
            vec![with_tags(&["project=demo"])],
        ),
        ("project=demo", &["project=demo"], vec![]),
        (
            "project=demo, team=core",
            &["project=demo", "team=core"],
            vec![with_tags(&["project=demo", "team=core"])],
        ),
        ("", &[], vec![with_tags(&[])]),
        ("", &[], vec![]),
    ];
    for (run, (tags, accepted, sent)) in steps.into_iter().enumerate() {
        assert_eq!(conversation.capture(&workspace, tags), sent, "run {run}");
        let state = conversation.state();
        let stored = state["event_tags"].as_array().cloned().unwrap_or_default();
        assert_eq!(stored, accepted, "run {run}");
        let key: Value = serde_json::from_str(state["commit_policy"].as_str().unwrap()).unwrap();
        assert_eq!(key, policy(), "run {run}: the policy's key holds no tags");
    }
}

/// Tags that the server did not accept are not the session's yet, so the next run sends them
/// again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tags_are_sent_again_after_a_failure() {
    let mut conversation = Conversation::new().await;
    let home = conversation.temp.path().to_path_buf();
    conversation.capture(&home, "branch=one");

    let failing = Router::new()
        .route(
            "/api/v1/sessions/{session_id}/messages",
            post(handle_add_message),
        )
        .route(
            "/api/v1/sessions/{session_id}/config",
            patch(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        )
        .with_state(conversation.mock.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let failing_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, failing).await });
    setup_test_ovcli(&home, &failing_url, "key");
    conversation.capture(&home, "branch=two");
    assert_eq!(conversation.state()["event_tags"], json!(["branch=one"]));

    let working_url = format!("http://{}", conversation.server.addr);
    setup_test_ovcli(&home, &working_url, "key");
    assert_eq!(
        conversation.capture(&home, "branch=two"),
        [with_tags(&["branch=two"])]
    );
    assert_eq!(conversation.state()["event_tags"], json!(["branch=two"]));
}

/// `{branch}` is the branch of the checkout the worker runs in. A linked worktree has its own,
/// and without one the tag is left out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_tag_follows_the_checkout() {
    let mut conversation = Conversation::new().await;
    let home = conversation.temp.path().to_path_buf();
    let (repo, worktree, plain) = (home.join("demo"), home.join("tree"), home.join("plain"));
    let admin = repo.join(".git/worktrees/tree");
    for dir in [&admin, &worktree.join("src"), &plain] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(admin.join("HEAD"), "ref: refs/heads/feature/tags\n").unwrap();
    fs::write(admin.join("commondir"), "../..\n").unwrap();
    fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", admin.display()),
    )
    .unwrap();

    let tags = "branch={branch},project=demo";
    assert_eq!(
        conversation.capture(&repo, tags),
        [with_tags(&["branch=main", "project=demo"])]
    );
    assert_eq!(
        conversation.capture(&worktree.join("src"), tags),
        [with_tags(&["branch=feature/tags", "project=demo"])]
    );
    fs::write(
        admin.join("HEAD"),
        "0123456789abcdef0123456789abcdef01234567\n",
    )
    .unwrap();
    assert_eq!(
        conversation.capture(&worktree, tags),
        [with_tags(&["project=demo"])],
        "a detached HEAD has no branch"
    );
    let unchanged: [Value; 0] = [];
    assert_eq!(
        conversation.capture(&plain, tags),
        unchanged,
        "nor has a directory outside any repository"
    );
}

/// The model learns from `ov-agy status` which tags to search with, so both commands list the
/// resolved ones, here from the repository's own file, and say nothing when there are none.
#[test]
fn status_and_doctor_list_the_tags() {
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), "http://127.0.0.1:9", "key");
    let repo = temp.path().join("demo");
    fs::create_dir_all(repo.join(".openviking")).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let envs = worker_envs(temp.path(), &paths);
    let cwd = repo.display().to_string();
    let run = |command: &str, more: &[&str]| {
        let args = [&[command, "--offline", "--cwd", &cwd][..], more].concat();
        run_with(&args, &envs).stdout
    };
    let lines = [
        ("status", "tags      team=core, branch=main"),
        ("doctor", "event tags: team=core, branch=main"),
    ];
    for (command, _) in lines {
        let shown = run(command, &[]);
        assert!(!shown.contains("tags"), "{command}: {shown}");
    }

    fs::write(
        repo.join(".openviking/config.json"),
        r#"{"capture": {"event_tags": ["team=core", "branch={branch}"]}}"#,
    )
    .unwrap();
    for (command, line) in lines {
        let shown = run(command, &[]);
        assert!(shown.contains(line), "{command}: no {line:?} in {shown}");
        let report: Value = serde_json::from_str(&run(command, &["--json"])).unwrap();
        assert_eq!(report["event_tags"], json!(["team=core", "branch=main"]));
        assert!(!shown.contains("capture.event_tags"), "{command}: {shown}");
    }
}
