//! `ov-agy redact` shows what `redactSecrets` removes from a message. What it prints must be what
//! capture sends, and the command itself must not become a way for a credential to get out.

use super::*;

const API_KEY: &str = "made-up-user-key-0123";
const GATEWAY_SECRET: &str = "made-up-gateway-value";
const PASSWORD: &str = "Harbor2024x";

fn redact(file: &str, stdin: &str, envs: &[(String, String)]) -> CommandOutput {
    let refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    run_hook_cmd(&["redact", file], stdin, &refs)
}

/// Every file under `dir` with its content.
pub(super) fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(snapshot(&path));
        } else {
            files.push((path.clone(), fs::read(&path).unwrap()));
        }
    }
    files.sort();
    files
}

/// The same message, captured by the worker with `redactSecrets` on and given to the command as a
/// file and on stdin with the setting unset, off and on: one result. The message needs the rules,
/// the configured key and header, and the learning step: the token starts with the password, so
/// without that step its last mention would keep its tail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_output_equals_what_capture_sends() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), API_KEY);
    let mut envs = worker_envs(temp.path(), &paths);
    envs.push((
        "OPENVIKING_EXTRA_HEADERS".to_string(),
        json!({ "CF-Access-Client-Secret": GATEWAY_SECRET }).to_string(),
    ));
    let setting = |value: &str| {
        let mut envs = envs.clone();
        envs.push(("OPENVIKING_REDACT_SECRETS".to_string(), value.to_string()));
        envs
    };

    // Token-shaped values are put together here so that secret scanners do not flag them.
    let github = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
    let text = format!(
        "Rotate these after the deploy:\n\
         export DB_PASSWORD={PASSWORD}\n\
         export API_TOKEN={PASSWORD}-prod-77\n\
         git push https://bot:{github}@git.example.com/app.git\r\n\
         {{\"token\": \"Bearer {github}\"}}\n\
         our key is {API_KEY}, the gateway wants {GATEWAY_SECRET}\n\
         then check that {PASSWORD}-prod-77 still logs in"
    );
    let expected = "Rotate these after the deploy:\n\
         export DB_PASSWORD=[REDACTED]\n\
         export API_TOKEN=[REDACTED]\n\
         git push https://bot:[REDACTED:github-token]@git.example.com/app.git\r\n\
         {\"token\": \"[REDACTED]\"}\n\
         our key is [REDACTED:openviking-api-key], the gateway wants [REDACTED:header]\n\
         then check that [REDACTED:token] still logs in";

    let transcript = temp.path().join("transcript.jsonl");
    write_transcript(
        &transcript,
        &[
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":text}),
        ],
    );
    let out = run_with(
        &[
            "worker",
            "--conversation-id",
            "preview",
            "--transcript-path",
            &transcript.display().to_string(),
            "--cwd",
            &temp.path().display().to_string(),
        ],
        &setting("1"),
    );
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let sent = mock.captured_messages.lock().unwrap()[0].body["parts"][0]["text"].clone();
    assert_eq!(sent, expected);

    let file = temp.path().join("message.txt");
    fs::write(&file, &text).unwrap();
    let file = file.display().to_string();
    for (name, envs) in [
        ("unset", envs.clone()),
        ("off", setting("0")),
        ("on", setting("1")),
    ] {
        for (source, stdin) in [(file.as_str(), ""), ("-", text.as_str())] {
            let out = redact(source, stdin, &envs);
            assert_eq!(out.exit_code, 0, "{}", out.stderr);
            assert_eq!(out.stdout, expected, "{source}, redactSecrets {name}");
            assert_eq!(
                out.stderr,
                "redacted 7 values: 3 token, 1 github token, 1 header, 1 openviking api key, 1 \
                 password\n"
            );
        }
    }
}

#[test]
fn clean_text_comes_back_byte_for_byte() {
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), "http://127.0.0.1:9", API_KEY);
    let envs = worker_envs(temp.path(), &paths);
    let file = temp.path().join("clean.txt");
    for text in [
        "no newline at the end",
        "one\r\ntwo\r\n",
        "\u{feff}\n\n  password: ${DB_PASSWORD}\t\0\n\n",
        "",
    ] {
        fs::write(&file, text).unwrap();
        for (source, stdin) in [(file.display().to_string().as_str(), ""), ("-", text)] {
            let out = redact(source, stdin, &envs);
            assert_eq!(out.exit_code, 0, "{}", out.stderr);
            assert_eq!(out.stdout, text, "{source}");
            assert_eq!(out.stderr, "nothing to redact\n");
        }
    }
}

/// Input that cannot be processed whole gives one line on stderr and nothing on stdout. The line
/// does not repeat the argument, which can be the text itself, passed by mistake.
#[test]
fn unusable_input_exits_2() {
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), "http://127.0.0.1:9", API_KEY);
    let envs = worker_envs(temp.path(), &paths);
    let binary = temp.path().join("binary");
    fs::write(
        &binary,
        [format!("password={PASSWORD} ").as_bytes(), b"\xff"].concat(),
    )
    .unwrap();
    let large = temp.path().join("large");
    fs::File::create(&large)
        .unwrap()
        .set_len(16 * 1024 * 1024 + 1)
        .unwrap();
    for (file, reason) in [
        (format!("password={PASSWORD}"), "cannot read the input: "),
        (temp.path().display().to_string(), "cannot read the input: "),
        (binary.display().to_string(), "the input is not UTF-8\n"),
        (
            large.display().to_string(),
            "the input is larger than 16 MiB\n",
        ),
    ] {
        let out = redact(&file, "", &envs);
        assert_eq!(out.exit_code, 2, "{reason}{}", out.stderr);
        assert_eq!(out.stdout, "", "{reason}");
        assert!(
            out.stderr.starts_with(&format!("ov-agy redact: {reason}")),
            "{}",
            out.stderr
        );
        assert_eq!(out.stderr.lines().count(), 1, "{}", out.stderr);
        assert!(!out.stderr.contains(PASSWORD), "{}", out.stderr);
    }
}

/// With debug logging on, the command still leaves every file as it was, connects to nothing and
/// names no value on stderr.
#[test]
fn a_run_leaves_no_trace_of_the_input() {
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let temp = TempDir::new().unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let paths = setup_test_ovcli(temp.path(), &url, API_KEY);
    let mut envs = worker_envs(temp.path(), &paths);
    envs.push(("OPENVIKING_DEBUG".to_string(), "1".to_string()));
    let text = format!("export DB_PASSWORD={PASSWORD}\nthe key is {API_KEY}\n");
    let file = temp.path().join("message.txt");
    fs::write(&file, &text).unwrap();

    let before = snapshot(temp.path());
    for (source, stdin) in [(file.display().to_string().as_str(), ""), ("-", &text)] {
        let out = redact(source, stdin, &envs);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        assert_eq!(
            out.stderr,
            "redacted 2 values: 1 openviking api key, 1 password\n"
        );
    }
    assert_eq!(snapshot(temp.path()), before);
    server.set_nonblocking(true).unwrap();
    assert_eq!(
        server.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "the command connected to the server"
    );
}

/// `ov-agy redact big.txt | head -1`: a reader that has enough is not a failure.
#[test]
fn a_closed_stdout_is_not_a_failure() {
    let temp = TempDir::new().unwrap();
    let file = temp.path().join("big.txt");
    // Far more than a pipe holds, so the command is still writing when the reader leaves.
    let rest = "an ordinary line of text\n".repeat(50_000);
    fs::write(&file, format!("export DB_PASSWORD={PASSWORD}\n{rest}")).unwrap();
    let mut child = Command::new(ov_agy_bin())
        .arg("redact")
        .arg(&file)
        .env_clear()
        .env("HOME", temp.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(first, "export DB_PASSWORD=[REDACTED]\n");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "redacted 1 value: 1 password\n"
    );
    assert_eq!(out.status.code(), Some(0));
}
