//! `ov-agy statusline`, the line agy's CLI shows in its status bar, run the way agy runs it: its
//! JSON on stdin, and nothing that names the data directory.

use super::host::{write_last_recall, write_queue, write_state_in, Home};
use super::*;

/// The line for `input`. Whatever the input, it is one line, exit 0 and silence on stderr.
fn line(home: &Home, input: &str, envs: &[(&str, &str)]) -> String {
    let out = home.run(&["statusline"], input, envs);
    one_line(&out)
}

fn one_line(out: &CommandOutput) -> String {
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""), "{out:?}");
    let line = out.stdout.strip_suffix('\n').unwrap_or_default();
    assert!(!line.is_empty(), "nothing was printed: {out:?}");
    assert!(!line.contains(['\n', '\r']), "more than one line: {out:?}");
    line.to_string()
}

fn yellow(text: &str) -> String {
    format!("\u{1b}[33m{text}\u{1b}[0m")
}

/// How the last recall of a conversation ended, as its state keeps it.
fn ended(outcome: &str) -> Value {
    json!({"outcome": outcome, "latency_ms": 812})
}

/// Each state hides the ones after it, and the first two are the whole line.
#[test]
fn the_capture_state_comes_first_and_the_first_match_wins() {
    let home = Home::new("http://127.0.0.1:9");
    let cli = home.data_dir("antigravity-cli", "openviking");
    write_state_in(&cli, "loud", 0, json!({}));
    let private_turn = json!({"private_turn": true, "last_recall": ended("injected")});
    write_state_in(&cli, "private", 0, private_turn);
    write_state_in(
        &cli,
        "quiet",
        0,
        json!({"capture_off": "forgotten", "private_turn": true}),
    );
    write_queue(&cli, "0123abcd", 2);
    let workspace = home.path().join("private");
    let of = |id: &str| json!({"conversation_id": id, "cwd": workspace}).to_string();
    let (quiet, private, loud) = (of("quiet"), of("private"), of("loud"));

    let off = ("OPENVIKING_MEMORY_ENABLED", "0");
    let bypass = ("OPENVIKING_BYPASS_SESSION", "1");
    let no_capture = ("OPENVIKING_AUTO_CAPTURE", "0");
    let queue = yellow("queue 2");
    assert_eq!(
        line(&home, &quiet, &[off, bypass, no_capture]),
        "OpenViking off"
    );
    assert_eq!(
        line(&home, &quiet, &[bypass, no_capture]),
        "OpenViking bypassed"
    );
    assert_eq!(
        line(&home, &quiet, &[no_capture]),
        format!(
            "OpenViking {} · {queue}",
            yellow("not captured (forgotten)")
        )
    );
    // Nothing is recalled in a private turn, so the recall of the turn before says nothing.
    for no_recall in [&[][..], &[("OPENVIKING_AUTO_RECALL", "0"), no_capture]] {
        assert_eq!(
            line(&home, &private, no_recall),
            format!("OpenViking private turn · {queue}")
        );
    }
    assert_eq!(
        line(&home, &loud, &[no_capture]),
        format!("OpenViking capture off · {queue}")
    );
    assert_eq!(
        line(&home, &loud, &[]),
        format!("OpenViking capturing · {queue}")
    );

    // Whatever a state file holds, it cannot add a line or a colour.
    write_state_in(&cli, "odd", 0, json!({"capture_off": "a\nb\u{1b}[31mc"}));
    let odd = json!({"conversation_id": "odd"}).to_string();
    assert_eq!(
        line(&home, &odd, &[]),
        format!(
            "OpenViking {} · {queue}",
            yellow("not captured (a b [31mc)")
        )
    );

    // The hooks match the patterns against the conversation and the workspace, so does this.
    let by_directory = format!("{}/priv*", home.path().display());
    for pattern in ["lou*", by_directory.as_str()] {
        let envs = [("OPENVIKING_BYPASS_SESSION_PATTERNS", pattern)];
        assert_eq!(
            line(&home, &loud, &envs),
            "OpenViking bypassed",
            "{pattern}"
        );
    }
}

/// The settings are those of the conversation's workspace, wherever agy starts the command.
#[test]
fn the_workspace_in_the_input_supplies_the_repository_settings() {
    let home = Home::new("http://127.0.0.1:9");
    let quiet = home.path().join("quiet");
    fs::create_dir_all(quiet.join(".openviking")).unwrap();
    fs::write(
        quiet.join(".openviking/config.json"),
        json!({"capture": {"enabled": false}, "recall": {"enabled": false}}).to_string(),
    )
    .unwrap();
    let elsewhere = home.path().join("elsewhere");
    let shown = |mut input: Value| {
        input["conversation_id"] = json!("c");
        line(&home, &input.to_string(), &[])
    };
    let off = "OpenViking capture off · recall off";
    let on = "OpenViking capturing";
    assert_eq!(shown(json!({"cwd": quiet})), off);
    assert_eq!(shown(json!({"workspace": {"current_dir": quiet}})), off);
    let both = json!({"workspace": {"current_dir": elsewhere}, "cwd": quiet});
    assert_eq!(
        shown(both),
        on,
        "the workspace counts, not the working directory"
    );
}

/// Several conversations can be open at once, and each has its own line.
#[test]
fn each_conversation_shows_its_own_last_recall() {
    let home = Home::new("http://127.0.0.1:9");
    let cli = home.data_dir("antigravity-cli", "openviking");
    let found =
        |memories: usize| json!({"outcome": "injected", "latency_ms": 812, "memories": memories});
    // Also holds what a search after a failed command found, which is no part of the recall.
    let uris = json!(["viking://~/memories/a.md", "viking://~/memories/b.md"]);
    // The product's last recall, which `status` reports, is another conversation's.
    write_last_recall(&cli, "elsewhere", "failed");
    let cases = [
        (
            "injected",
            json!({"recalled_uris": uris, "last_recall": found(4)}),
            " · recall 4 memories, 0.8 s".to_string(),
        ),
        (
            "single",
            json!({"recalled_uris": uris, "last_recall": found(1)}),
            " · recall 1 memory, 0.8 s".to_string(),
        ),
        (
            // Text that names no source is no recall of 0 memories.
            "unnamed",
            json!({"recalled_uris": uris, "last_recall": found(0)}),
            " · recall 0.8 s".to_string(),
        ),
        (
            "nothing",
            json!({"last_recall": ended("no_relevant")}),
            " · nothing relevant".to_string(),
        ),
        (
            // The memories of the recall before that one say nothing about it.
            "failed",
            json!({"recalled_uris": uris, "last_recall": ended("failed")}),
            format!(" · {}", yellow("recall failed")),
        ),
        ("not yet", json!({"recalled_uris": uris}), String::new()),
        (
            "of a later version",
            json!({"last_recall": ended("postponed")}),
            String::new(),
        ),
    ];
    for (id, state, _) in &cases {
        write_state_in(&cli, id, 0, state.clone());
    }
    for (id, _, recall) in &cases {
        let input = json!({"conversation_id": id}).to_string();
        assert_eq!(
            line(&home, &input, &[]),
            format!("OpenViking capturing{recall}"),
            "{id}"
        );
        assert_eq!(
            line(&home, &input, &[("OPENVIKING_AUTO_RECALL", "0")]),
            "OpenViking capturing · recall off",
            "{id}"
        );
    }
}

/// From the hook to the line: what a conversation's recall brought, and that it failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_line_follows_the_recall_hook() {
    let server = spawn_mock_ov_server(Arc::new(MockServerState::default())).await;
    let home = Home::new(&format!("http://{}", server.addr));
    let cli = home.data_dir("antigravity-cli", "openviking");
    let recall = |id: &str, more: &[(&str, &str)]| {
        let transcript = home.path().join(format!("{id}.jsonl"));
        let message = json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT",
            "content": "<USER_REQUEST>\nHow do we deploy the site?\n</USER_REQUEST>"});
        fs::write(&transcript, format!("{message}\n")).unwrap();
        let input = json!({"conversationId": id, "transcriptPath": transcript, "invocationNum": 0,
            "workspacePaths": [home.path()]});
        let mut envs = vec![("PLUGIN_DATA", cli.to_str().unwrap())];
        envs.extend_from_slice(more);
        let out = home.run(&["hook", "pre-invocation"], &input.to_string(), &envs);
        assert_eq!(out.exit_code, 0, "{out:?}");
    };
    recall("answered", &[]);
    recall("refused", &[("OPENVIKING_URL", "http://127.0.0.1:9")]);
    let shown = |id: &str| line(&home, &json!({"conversation_id": id}).to_string(), &[]);
    let answered = shown("answered");
    let start = "OpenViking capturing · recall 1 memory, ";
    assert!(answered.starts_with(start), "{answered}");
    let failed = format!("OpenViking capturing · {}", yellow("recall failed"));
    assert_eq!(shown("refused"), failed);
}

/// Turns of every identity wait in the same data directory, and none of them is delivered.
#[test]
fn the_queue_counts_every_scope_of_the_data_directory() {
    let home = Home::new("http://127.0.0.1:9");
    let cli = home.data_dir("antigravity-cli", "openviking");
    write_queue(&cli, "0123abcd", 5);
    write_queue(&cli, "4567cdef", 7);
    write_queue(&home.data_dir("antigravity", "openviking"), "0123abcd", 3);
    let input = json!({"conversation_id": "c"}).to_string();
    assert_eq!(
        line(&home, &input, &[]),
        format!("OpenViking capturing · {}", yellow("queue 12"))
    );
}

/// Input that names no conversation, or none that can be read: settings and the queue are still
/// true, and nothing is claimed about a conversation.
#[test]
fn without_a_conversation_only_the_settings_and_the_queue_are_shown() {
    let home = Home::new("http://127.0.0.1:9");
    let cli = home.data_dir("antigravity-cli", "openviking");
    // Hooks without a conversation id keep their state under this name.
    let hidden = json!({"capture_off": "forgotten", "last_recall": ended("failed")});
    write_state_in(&cli, "default", 0, hidden);
    write_queue(&cli, "0123abcd", 1);
    let queue = yellow("queue 1");
    for input in [
        "",
        "{",
        "not json",
        "null",
        "[1, 2]",
        "{}",
        r#"{"conversation_id": null, "workspace": 7, "cwd": [], "terminal_width": "wide"}"#,
        r#"{"conversation_id": "  "}"#,
        r#"{"conversation_id": 42}"#,
    ] {
        assert_eq!(
            line(&home, input, &[]),
            format!("OpenViking · {queue}"),
            "{input:?}"
        );
    }
    let settings = [
        ("OPENVIKING_AUTO_CAPTURE", "0"),
        ("OPENVIKING_AUTO_RECALL", "0"),
    ];
    assert_eq!(
        line(&home, "", &settings),
        format!("OpenViking capture off · recall off · {queue}")
    );
    // No file at all, not even a configuration.
    let nothing = TempDir::new().unwrap();
    let nowhere = nothing.path().join("missing").display().to_string();
    let envs = [("HOME", nowhere.as_str()), ("OPENVIKING_HOME", "")];
    assert_eq!(
        one_line(&run_hook_cmd(&["statusline"], "", &envs)),
        "OpenViking off"
    );
}

/// Any program can have set a variable that is not UTF-8, and it stops none of the commands that
/// tell what the plugin does.
#[cfg(unix)]
#[test]
fn a_variable_that_is_not_utf8_is_skipped() {
    use std::os::unix::ffi::OsStrExt;
    let home = Home::new("http://127.0.0.1:9");
    for args in [
        &["statusline"][..],
        &["status", "--offline"],
        &["doctor", "--offline", "--json"],
    ] {
        let out = Command::new(ov_agy_bin())
            .args(args)
            .env_remove("OPENVIKING_PLUGIN_DATA")
            .env_remove("PLUGIN_DATA")
            .envs(home.envs(&[]))
            .env("SOME_TOOL", std::ffi::OsStr::from_bytes(b"caf\xe9"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {stderr}");
        assert!(!out.stdout.is_empty(), "{args:?} printed nothing");
    }
}

/// agy passes the account's e-mail address. Nothing of the input may leave the process other
/// than through the line, and the line has none of it; no file is written either.
#[test]
fn nothing_of_the_input_is_printed_logged_or_stored() {
    fn files_under(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        for entry in fs::read_dir(dir).unwrap().map(Result::unwrap) {
            let path = entry.path();
            if path.is_dir() {
                files.extend(files_under(&path));
            } else {
                let bytes = fs::read(&path).unwrap();
                files.push((path, bytes));
            }
        }
        files.sort();
        files
    }
    let home = Home::new("http://127.0.0.1:9");
    let cli = home.data_dir("antigravity-cli", "openviking");
    write_state_in(&cli, "c", 0, json!({"capture_off": "forgotten"}));
    write_queue(&cli, "0123abcd", 1);
    let before = files_under(home.path());
    let email = "someone@example.com";
    let whole = json!({"conversation_id": "c", "email": email, "cwd": home.path(),
        "terminal_width": 120, "agent_state": "idle"})
    .to_string();
    for input in [
        whole.clone(),
        whole[..whole.len() - 1].to_string(),
        format!("{whole} {email}"),
        json!({"conversation_id": email, "email": email}).to_string(),
        email.to_string(),
    ] {
        let out = home.run(&["statusline"], &input, &[("OPENVIKING_DEBUG", "1")]);
        one_line(&out);
        assert!(!out.stdout.contains(email), "{input}: {}", out.stdout);
    }
    let after = files_under(home.path());
    assert!(
        !after
            .iter()
            .any(|(_, bytes)| String::from_utf8_lossy(bytes).contains(email)),
        "the address reached a file"
    );
    assert_eq!(after, before, "no file was written");
}

/// Input over 1 MiB is not agy's. What follows the limit is never read, so it cannot matter.
#[test]
fn at_most_one_mebibyte_is_read() {
    let home = Home::new("http://127.0.0.1:9");
    let shown = |input: &str| {
        let mut child = Command::new(ov_agy_bin())
            .arg("statusline")
            .env_remove("OPENVIKING_PLUGIN_DATA")
            .env_remove("PLUGIN_DATA")
            .envs(home.envs(&[]))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The command may be gone before it was offered everything.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let out = child.wait_with_output().unwrap();
        one_line(&CommandOutput {
            exit_code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    };
    let limit = 1 << 20;
    let input = json!({"conversation_id": "c"}).to_string();
    let filled = input.clone() + &" ".repeat(limit - input.len());
    assert_eq!(shown(&filled), "OpenViking capturing");
    assert_eq!(shown(&(filled + "no JSON")), "OpenViking capturing");
    assert_eq!(shown(&(" ".repeat(limit) + &input)), "OpenViking");
}

/// Someone who tries the command in a terminal gets the line, not a command waiting for input.
/// `script` runs it on a terminal of its own, and nothing is ever typed there.
#[cfg(unix)]
#[test]
fn a_terminal_is_not_read() {
    let home = Home::new("http://127.0.0.1:9");
    let bin = ov_agy_bin();
    let mut script = Command::new("script");
    if cfg!(target_os = "linux") {
        let command = format!("'{}' statusline", bin.display());
        script.args(["-qec", &command, "/dev/null"]);
    } else {
        script.args(["-q", "/dev/null"]).arg(&bin).arg("statusline");
    }
    let mut child = script
        .env_remove("OPENVIKING_PLUGIN_DATA")
        .env_remove("PLUGIN_DATA")
        .envs(home.envs(&[]))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("script(1) must run");
    // Closing this pipe would end the input of a command that does read the terminal.
    let typing = child.stdin.take();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let finished = loop {
        if child.try_wait().unwrap().is_some() {
            break true;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            break false;
        }
        thread::sleep(Duration::from_millis(20));
    };
    drop(typing);
    let out = child.wait_with_output().unwrap();
    assert!(finished, "the command waits for the terminal");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim_end(),
        "OpenViking"
    );
}

/// The width counts characters: the separator and the ellipsis are longer in bytes, and colour
/// codes take no room. The recall goes first, since the rest tells whether memory works.
#[test]
fn a_narrow_terminal_drops_the_recall_and_then_cuts_the_end() {
    let home = Home::new("http://127.0.0.1:9");
    let cli = home.data_dir("antigravity-cli", "openviking");
    write_state_in(&cli, "c", 0, json!({"last_recall": ended("failed")}));
    write_queue(&cli, "0123abcd", 12);
    let shown = |width: usize| {
        let input = json!({"conversation_id": "c", "terminal_width": width});
        line(&home, &input.to_string(), &[])
    };
    let (recall, queue) = (yellow("recall failed"), yellow("queue 12"));
    let everything = format!("OpenViking capturing · {recall} · {queue}");
    let without_recall = format!("OpenViking capturing · {queue}");
    assert_eq!(
        "OpenViking capturing · recall failed · queue 12"
            .chars()
            .count(),
        47
    );
    assert_eq!(shown(47), everything);
    assert_eq!(shown(46), without_recall);
    assert_eq!("OpenViking capturing · queue 12".chars().count(), 31);
    assert_eq!(shown(31), without_recall);
    assert_eq!(
        shown(30),
        format!("OpenViking capturing · {}", yellow("queue …"))
    );
    assert_eq!(shown(20), "OpenViking capturin…");
    assert_eq!(shown(1), "…");
    assert_eq!(shown(0), everything, "agy does not know the width");
}

/// The three states that call for a look are yellow, unless the user wants no colour.
#[test]
fn no_color_leaves_the_line_plain() {
    let home = Home::new("http://127.0.0.1:9");
    let cli = home.data_dir("antigravity-cli", "openviking");
    let state = json!({"capture_off": "forgotten", "last_recall": ended("failed")});
    write_state_in(&cli, "c", 0, state);
    write_queue(&cli, "0123abcd", 3);
    let input = json!({"conversation_id": "c"}).to_string();
    let coloured = format!(
        "OpenViking {} · {} · {}",
        yellow("not captured (forgotten)"),
        yellow("recall failed"),
        yellow("queue 3")
    );
    assert_eq!(line(&home, &input, &[]), coloured);
    assert_eq!(line(&home, &input, &[("NO_COLOR", "")]), coloured);
    assert_eq!(
        line(&home, &input, &[("NO_COLOR", "1")]),
        "OpenViking not captured (forgotten) · recall failed · queue 3"
    );
}

/// The directory a variable names, else the one with the conversation, else the CLI's: only the
/// CLI has a status bar, and what waits outside agy is not for it to show.
#[test]
fn the_data_directory_follows_the_conversation_unless_a_variable_names_it() {
    let home = Home::new("http://127.0.0.1:9");
    let cli = home.data_dir("antigravity-cli", "openviking");
    let desktop = home.data_dir("antigravity", "openviking");
    let named = home.path().join("named");
    let outside = home.outside_agy();
    let queue = |n: usize| format!("OpenViking capturing · {}", yellow(&format!("queue {n}")));
    let shown = |id: &str, envs: &[(&str, &str)]| {
        line(&home, &json!({"conversation_id": id}).to_string(), envs)
    };
    write_queue(&outside, "0123abcd", 4);
    write_queue(&desktop, "0123abcd", 2);
    let settings = "OpenViking capturing";
    assert_eq!(shown("new", &[]), settings, "the CLI has none yet");

    for (dir, turns) in [(&cli, 1), (&desktop, 2), (&named, 3)] {
        write_queue(dir, "0123abcd", turns);
    }
    write_state_in(&cli, "in-cli", 7200, json!({}));
    write_state_in(&desktop, "in-desktop", 0, json!({}));
    assert_eq!(shown("in-desktop", &[]), queue(2));
    assert_eq!(shown("in-cli", &[]), queue(1));
    assert_eq!(shown("new", &[]), queue(1), "not the busier desktop app");
    let variable = [("PLUGIN_DATA", named.to_str().unwrap())];
    assert_eq!(shown("in-desktop", &variable), queue(3));
}

/// The status bar asks for the line several times a second, so it never asks the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_server_hears_nothing_of_it() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let home = Home::new(&format!("http://{}", server.addr));
    let input = json!({"conversation_id": "c"}).to_string();
    assert_eq!(line(&home, &input, &[]), "OpenViking capturing");
    assert_eq!(mock.observed_auth_headers.lock().unwrap().len(), 0);
}
