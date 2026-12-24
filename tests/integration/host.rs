//! `status` and `doctor` run from a terminal or from the agent's shell, where nothing names the
//! data directory. They read the one whose hooks are at work, or the one `--host` names.

use super::*;

const HOUR: u64 = 60 * 60;

/// A made-up home directory with a configured plugin, and no data directory yet.
pub(super) struct Home {
    temp: TempDir,
    pub(super) paths: TestConfigPaths,
}

impl Home {
    pub(super) fn new(base_url: &str) -> Self {
        let temp = TempDir::new().unwrap();
        let paths = setup_test_ovcli(temp.path(), base_url, "key");
        Self { temp, paths }
    }

    pub(super) fn path(&self) -> &Path {
        self.temp.path()
    }

    /// Where the agy product `product` keeps the data of `plugin`.
    pub(super) fn data_dir(&self, product: &str, plugin: &str) -> PathBuf {
        let gemini = self.path().join(".gemini");
        gemini.join(product).join("plugin_data").join(plugin)
    }

    /// Where a run outside agy keeps it.
    pub(super) fn outside_agy(&self) -> PathBuf {
        self.paths.ov_home.join("agy-plugin")
    }

    /// The environment of a run by hand, then `more`. A blank variable counts as unset, so the
    /// environment of the test run has no say.
    pub(super) fn envs<'a>(&'a self, more: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        let mut envs = vec![
            ("HOME", self.path().to_str().unwrap()),
            ("OPENVIKING_HOME", self.paths.ov_home.to_str().unwrap()),
            (
                "OPENVIKING_CLI_CONFIG_FILE",
                self.paths.cli_conf.to_str().unwrap(),
            ),
            ("OPENVIKING_STATE_DIR", ""),
            ("ANTIGRAVITY_CONVERSATION_ID", ""),
            ("NO_COLOR", ""),
        ];
        envs.extend_from_slice(more);
        envs
    }

    pub(super) fn run(&self, args: &[&str], stdin: &str, more: &[(&str, &str)]) -> CommandOutput {
        run_hook_cmd(args, stdin, &self.envs(more))
    }

    /// The JSON report of `status` or `doctor`.
    fn report(&self, args: &[&str], more: &[(&str, &str)]) -> Value {
        let out = self.run(args, "", more);
        assert_eq!(out.exit_code, 0, "{args:?}: {}", out.stderr);
        serde_json::from_str(&out.stdout)
            .unwrap_or_else(|err| panic!("{args:?} printed no JSON ({err}): {}", out.stdout))
    }
}

/// State of conversation `id` in the data directory `dir`, last written `age_secs` ago.
pub(super) fn write_state_in(dir: &Path, id: &str, age_secs: u64, mut state: Value) {
    let states = dir.join("state");
    fs::create_dir_all(&states).unwrap();
    state["conversation_id"] = json!(id);
    state["ov_session_id"] = json!(format!("agy-{id}"));
    let mut file = fs::File::create(states.join(format!("{id}.json"))).unwrap();
    file.write_all(state.to_string().as_bytes()).unwrap();
    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(age_secs))
        .unwrap();
}

/// What `PreInvocation` records in `dir` after a recall for conversation `id`.
pub(super) fn write_last_recall(dir: &Path, id: &str, outcome: &str) {
    fs::create_dir_all(dir).unwrap();
    let snapshot = json!({
        "timestamp_ms": now_ms(), "conversation_id": id, "ov_session_id": format!("agy-{id}"),
        "peer_id": "", "outcome": outcome, "latency_ms": 812, "query_chars": 40,
        "injected_chars": if outcome == "injected" { 1200 } else { 0 },
    });
    fs::write(dir.join("last-recall.json"), snapshot.to_string()).unwrap();
}

/// `turns` queued entries in `dir` for one identity.
pub(super) fn write_queue(dir: &Path, scope: &str, turns: usize) {
    let queue = dir.join("wal").join(scope);
    fs::create_dir_all(&queue).unwrap();
    let entry = json!({"op": "commit", "session_id": "agy-c", "created_at_ms": now_ms()});
    fs::write(
        queue.join("pending.jsonl"),
        format!("{entry}\n").repeat(turns),
    )
    .unwrap();
}

/// Each rule against the directory that a later rule would pick. The later the rule, the newer
/// its directory here, so nothing wins by being the newest.
#[test]
fn the_first_rule_that_applies_picks_the_data_directory() {
    let home = Home::new("http://127.0.0.1:9");
    let named = home.path().join("named");
    let cli = home.data_dir("antigravity-cli", "openviking");
    let desktop = home.data_dir("antigravity", "openviking");
    let outside = home.outside_agy();
    write_state_in(&named, "in-named", 4 * HOUR, json!({}));
    write_state_in(&cli, "in-cli", 3 * HOUR, json!({}));
    // Hooks that get no conversation id keep their state under this name.
    write_state_in(&cli, "default", 3 * HOUR, json!({}));
    write_state_in(&desktop, "in-desktop", 2 * HOUR, json!({}));
    write_state_in(&outside, "in-outside", HOUR, json!({}));

    let var = |name: &'static str, dir: &Path| (name, dir.display().to_string());
    let conversation = |id: &str| ("ANTIGRAVITY_CONVERSATION_ID", id.to_string());
    let host_cli: &[&str] = &["--host", "cli"];
    let cases = [
        (
            "--host, not a variable",
            host_cli,
            vec![var("OPENVIKING_PLUGIN_DATA", &named)],
            (&cli, json!("cli")),
        ),
        (
            "--host, not the conversation",
            host_cli,
            vec![conversation("in-desktop")],
            (&cli, json!("cli")),
        ),
        (
            "--host, not the newest state",
            host_cli,
            vec![],
            (&cli, json!("cli")),
        ),
        (
            "OPENVIKING_PLUGIN_DATA, not the conversation",
            &[],
            vec![
                var("OPENVIKING_PLUGIN_DATA", &named),
                conversation("in-cli"),
            ],
            (&named, Value::Null),
        ),
        (
            "PLUGIN_DATA, not the newest state",
            &[],
            vec![var("PLUGIN_DATA", &named)],
            (&named, Value::Null),
        ),
        (
            "OPENVIKING_STATE_DIR, not the newest state",
            &[],
            vec![var("OPENVIKING_STATE_DIR", &named)],
            (&named, Value::Null),
        ),
        (
            "a variable that names a product's directory",
            &[],
            vec![var("PLUGIN_DATA", &cli)],
            (&cli, json!("cli")),
        ),
        (
            "the conversation, not the newest state",
            &[],
            vec![conversation("in-cli")],
            (&cli, json!("cli")),
        ),
        (
            "the conversation, also outside agy",
            &[],
            vec![conversation("in-outside")],
            (&outside, Value::Null),
        ),
        (
            "a conversation nothing has state for picks nothing",
            &[],
            vec![conversation("in-nothing")],
            (&desktop, json!("desktop")),
        ),
        (
            "a blank variable names nothing",
            &[],
            vec![
                ("OPENVIKING_PLUGIN_DATA", " ".to_string()),
                conversation(" "),
            ],
            (&desktop, json!("desktop")),
        ),
        (
            "the product with the newest state, not the newer directory outside agy",
            &[],
            vec![],
            (&desktop, json!("desktop")),
        ),
    ];
    let mut wrong = Vec::new();
    for (rule, args, envs, (dir, host)) in cases {
        let envs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        for command in ["status", "doctor"] {
            let args = [&[command, "--json", "--offline"][..], args].concat();
            let report = home.report(&args, &envs);
            let picked = if command == "status" {
                (report["data_dir"].clone(), report["host"].clone())
            } else {
                let dirs = report["data_dirs"].as_array().unwrap();
                let active = dirs.iter().find(|d| d["active"] == true).unwrap();
                (report["state_dir"].clone(), active["host"].clone())
            };
            if picked != (json!(dir), host.clone()) {
                wrong.push(format!("{command}, {rule}: {picked:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "\n{}\n", wrong.join("\n"));
}

/// Without a conversation in any product, the directory of runs outside agy stays the default,
/// also when a product has downloaded the binary and nothing else.
#[test]
fn without_a_conversation_in_agy_the_directory_outside_agy_is_read() {
    let home = Home::new("http://127.0.0.1:9");
    let picked = || {
        let report = home.report(&["status", "--json", "--offline"], &[]);
        (report["data_dir"].clone(), report.get("host").cloned())
    };
    let outside = (json!(home.outside_agy()), Some(Value::Null));
    assert_eq!(picked(), outside);
    let fresh = home.data_dir("antigravity-cli", "openviking");
    fs::create_dir_all(fresh.join("bin")).unwrap();
    fs::write(fresh.join("bin/ov-agy-v0.0.0"), "").unwrap();
    assert_eq!(picked(), outside);
}

/// A conversation that was continued in another product has state in both.
#[test]
fn a_conversation_in_two_products_is_read_where_it_was_last_written() {
    let home = Home::new("http://127.0.0.1:9");
    let cli = home.data_dir("antigravity-cli", "openviking");
    let desktop = home.data_dir("antigravity", "openviking");
    let ide = home.data_dir("antigravity-ide", "openviking");
    write_state_in(&ide, "newer", 0, json!({}));
    for (last, before) in [(&cli, &desktop), (&desktop, &cli)] {
        write_state_in(last, "both", HOUR, json!({}));
        write_state_in(before, "both", 2 * HOUR, json!({}));
        let envs = [("ANTIGRAVITY_CONVERSATION_ID", "both")];
        let report = home.report(&["status", "--json", "--offline"], &envs);
        assert_eq!(report["data_dir"], json!(last));
    }
}

/// A product can hold two copies of the plugin, each with a data directory of its own.
#[test]
fn a_product_with_several_directories_is_represented_by_the_busiest() {
    let home = Home::new("http://127.0.0.1:9");
    let stable = home.data_dir("antigravity-cli", "openviking");
    let dev = home.data_dir("antigravity-cli", "openviking-dev");
    write_state_in(
        &home.data_dir("antigravity", "openviking"),
        "d",
        0,
        json!({}),
    );
    let picked = || {
        let args = ["status", "--json", "--offline", "--host", "cli"];
        home.report(&args, &[])["data_dir"].clone()
    };
    write_state_in(&stable, "a", 2 * HOUR, json!({}));
    write_state_in(&dev, "b", HOUR, json!({}));
    assert_eq!(picked(), json!(dev));
    write_state_in(&stable, "a", 0, json!({}));
    assert_eq!(picked(), json!(stable));
}

/// A script must be able to tell "this product has never run the plugin" from a report, and
/// nothing is asked of the server for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_product_without_a_directory_is_exit_2_and_one_line_on_stderr() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let home = Home::new(&format!("http://{}", server.addr));
    let desktop = home.data_dir("antigravity", "openviking");
    write_state_in(&desktop, "d", 0, json!({}));
    for (command, json) in [
        ("status", false),
        ("status", true),
        ("doctor", false),
        ("doctor", true),
    ] {
        let mut args = vec![command, "--host", "ide"];
        args.extend(json.then_some("--json"));
        let out = home.run(&args, "", &[]);
        assert_eq!((out.exit_code, out.stdout.as_str()), (2, ""), "{args:?}");
        let line = out.stderr.strip_suffix('\n').unwrap_or_default();
        assert!(
            line.starts_with(&format!("ov-agy {command}: "))
                && line.contains("--host ide")
                && !line.contains('\n'),
            "{args:?}: {:?}",
            out.stderr
        );
    }
    assert_eq!(mock.observed_auth_headers.lock().unwrap().len(), 0);
}

/// The product stands next to the directory, and only a product's directory has one.
#[test]
fn status_names_the_product_after_the_directory() {
    let home = Home::new("http://127.0.0.1:9");
    let queue_line = || {
        let out = home.run(&["status", "--offline"], "", &[]);
        let line = out.stdout.lines().find(|l| l.starts_with("  queue "));
        line.unwrap_or_default().to_string()
    };
    let outside = home.outside_agy();
    let expected = format!("  queue     0 pending · data {}", outside.display());
    assert_eq!(queue_line(), expected);
    let ide = home.data_dir("antigravity-ide", "openviking");
    write_state_in(&ide, "i", 0, json!({}));
    let expected = format!("  queue     0 pending · data {} (ide)", ide.display());
    assert_eq!(queue_line(), expected);
}

/// `--host all`: every product, the busiest first, and one probe for all of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_host_all_reports_every_product_with_one_probe() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let home = Home::new(&format!("http://{}", server.addr));
    let probes = || mock.observed_auth_headers.lock().unwrap().len();
    let all = ["status", "--host", "all"];
    let all_json = ["status", "--json", "--host", "all"];

    // Nothing of agy yet: the directory outside agy is better than no output.
    let report = home.report(&all_json, &[]);
    let hosts = report["hosts"].as_array().unwrap();
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0]["data_dir"], json!(home.outside_agy()));

    let cli = home.data_dir("antigravity-cli", "openviking");
    let desktop = home.data_dir("antigravity", "openviking");
    let ide = home.data_dir("antigravity-ide", "openviking");
    write_state_in(&home.outside_agy(), "o", 0, json!({}));
    write_state_in(&cli, "c", 2 * HOUR, json!({}));
    write_last_recall(&cli, "c", "failed");
    write_state_in(&desktop, "d", HOUR, json!({}));
    write_last_recall(&desktop, "d", "injected");
    // A turn that waits to be sent is all there is of the third.
    write_queue(&ide, "0123abcd", 1);

    let before = probes();
    let report = home.report(&all_json, &[]);
    assert_eq!(probes() - before, 1, "one probe for every product");
    let blocks: Vec<[Value; 4]> = report["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|host| {
            [
                host["host"].clone(),
                host["data_dir"].clone(),
                host["last_recall"]["outcome"].clone(),
                host["server"]["reachable"].clone(),
            ]
        })
        .collect();
    assert_eq!(
        blocks,
        [
            [
                json!("desktop"),
                json!(desktop),
                json!("injected"),
                json!(true)
            ],
            [json!("cli"), json!(cli), json!("failed"), json!(true)],
            [json!("ide"), json!(ide), Value::Null, json!(true)],
        ]
    );

    let before = probes();
    let out = home.run(&all, "", &[]);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(probes() - before, 1, "one probe for every product");
    let blocks: Vec<&str> = out.stdout.trim_end().split("\n\n").collect();
    assert_eq!(blocks.len(), 3, "{}", out.stdout);
    for (block, product) in blocks.iter().zip(["desktop", "cli", "ide"]) {
        assert!(
            block.starts_with("OpenViking for agy v")
                && block.contains(&format!("({product})\n"))
                && block.contains(" · reachable · "),
            "{product}: {block}"
        );
    }
}

/// The activity of each product gets a section of its own. What is not about one product, such
/// as the checks of the install and the server, the queues of other identities and the debug
/// log that all products share, is reported once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doctor_host_all_repeats_only_the_activity_section() {
    let mock = Arc::new(MockServerState::default());
    mock.fail_messages_503.store(true, Ordering::SeqCst);
    let server = spawn_mock_ov_server(mock.clone()).await;
    let home = Home::new(&format!("http://{}", server.addr));
    let cli = home.data_dir("antigravity-cli", "openviking");
    let desktop = home.data_dir("antigravity", "openviking");
    let transcript = home.path().join("transcript.jsonl");
    write_transcript(
        &transcript,
        &[
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"Where do the backups live?"}),
        ],
    );
    let (transcript, cwd) = (transcript.to_str().unwrap(), home.path().to_str().unwrap());
    // The server is down for the CLI's turn, so it waits in the CLI's queue.
    let worker = home.run(
        &[
            "worker",
            "--conversation-id",
            "c",
            "--transcript-path",
            transcript,
            "--cwd",
            cwd,
        ],
        "",
        &[("OPENVIKING_PLUGIN_DATA", cli.to_str().unwrap())],
    );
    assert_eq!(worker.exit_code, 0, "{}", worker.stderr);
    write_state_in(&cli, "c", HOUR, json!({}));
    write_last_recall(&cli, "c", "failed");
    write_state_in(&desktop, "d", 0, json!({}));
    write_last_recall(&desktop, "d", "injected");
    write_queue(&desktop, "0123abcd", 2);
    let log = home.paths.ov_home.join("logs/agy.jsonl");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let entry = json!({"ts_ms": now_ms(), "component": "worker", "stage": "fatal_error", "detail": {"error": "disk full"}});
    fs::write(&log, format!("{entry}\n")).unwrap();

    let args = [
        "doctor",
        "--json",
        "--offline",
        "--cwd",
        cwd,
        "--host",
        "all",
    ];
    let report = home.report(&args, &[]);
    let sections: Vec<(&str, String)> = report["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|section| {
            let findings = section["findings"].as_array().unwrap();
            let titles = findings.iter().map(|f| f["title"].as_str().unwrap());
            (
                section["title"].as_str().unwrap(),
                titles.collect::<Vec<_>>().join("\n"),
            )
        })
        .collect();
    let titles: Vec<&str> = sections.iter().map(|(title, _)| *title).collect();
    assert_eq!(
        titles,
        [
            "Plugin install",
            "Configuration",
            "Server",
            "Recent activity (desktop)",
            "Recent activity (cli)",
            "All products",
        ]
    );
    let [_, _, _, (_, of_desktop), (_, of_cli), (_, of_all)] = sections.as_slice() else {
        unreachable!("the titles are checked above");
    };
    assert!(
        of_desktop.contains(": injected (") && of_desktop.contains("offline queue empty"),
        "{of_desktop}"
    );
    assert!(
        of_cli.contains(": failed (") && of_cli.contains("1 operation(s) in this identity's"),
        "{of_cli}"
    );
    for dir in [&desktop, &cli] {
        assert!(of_all.contains(dir.to_str().unwrap()), "{of_all}");
    }
    let everything: String = sections.iter().map(|(_, text)| text.as_str()).collect();
    for once in ["2 queued turn(s) in ", "1 error(s) recorded"] {
        assert_eq!(everything.matches(once).count(), 1, "{once}: {everything}");
        assert!(of_all.contains(once), "{once}: {of_all}");
    }
    assert_eq!(report["state_dir"], json!(desktop), "the busiest");
    assert_eq!(report["pending_wal_entries"], 0);
}

/// With no label to show, the path tells which directory a section is about: outside agy, and in
/// a product this version does not know.
#[test]
fn doctor_host_all_titles_a_directory_without_a_product_by_its_path() {
    let home = Home::new("http://127.0.0.1:9");
    let activity = || {
        let report = home.report(&["doctor", "--json", "--offline", "--host", "all"], &[]);
        let sections = report["sections"].as_array().unwrap().iter();
        let titles = sections.map(|section| section["title"].as_str().unwrap().to_string());
        titles
            .filter(|title| title.starts_with("Recent activity"))
            .collect::<Vec<_>>()
    };
    let title = |dir: &Path| format!("Recent activity ({})", dir.display());
    assert_eq!(activity(), [title(&home.outside_agy())]);
    let next = home.data_dir("antigravity-next", "openviking");
    write_state_in(&next, "n", 0, json!({}));
    assert_eq!(activity(), [title(&next)]);
}

/// `--host` changes what is read, not how the outcome is told: a failed check is exit 1 for a
/// person and `ok: false` with exit 0 for a script.
#[test]
fn doctor_keeps_its_exit_codes_with_a_host() {
    let home = Home::new("http://127.0.0.1:9");
    let cli = home.data_dir("antigravity-cli", "openviking");
    write_state_in(&cli, "c", 0, json!({}));
    for host in ["cli", "all"] {
        let args = ["doctor", "--timeout-ms", "250", "--host", host];
        let human = home.run(&args, "", &[]);
        assert_eq!(human.exit_code, 1, "{}{}", human.stdout, human.stderr);
        let title = if host == "all" {
            "== Recent activity (cli) =="
        } else {
            "== Recent activity =="
        };
        assert!(human.stdout.contains(title), "{}", human.stdout);
        let report = home.report(&[&args[..], &["--json"][..]].concat(), &[]);
        assert_eq!(report["ok"], false);
    }
}

/// "agy writes somewhere else" is for a directory that a variable names. One that `--host` or
/// the conversation picked is meant, however busy another product is.
#[test]
fn doctor_warns_of_a_busier_directory_only_when_a_variable_names_another() {
    let home = Home::new("http://127.0.0.1:9");
    let cli = home.data_dir("antigravity-cli", "openviking");
    let desktop = home.data_dir("antigravity", "openviking");
    write_state_in(&cli, "in-cli", HOUR, json!({}));
    write_state_in(&desktop, "in-desktop", 0, json!({}));
    let cli_path = cli.to_str().unwrap();
    let warned = |args: &[&str], envs: &[(&str, &str)]| {
        let args = [&["doctor", "--json", "--offline"][..], args].concat();
        let report = home.report(&args, envs);
        let warnings = report["warnings"].as_array().unwrap().iter();
        let mut texts = warnings.filter_map(|w| w.as_str().map(str::to_string));
        texts.find(|w| w.contains("agy last wrote plugin state to"))
    };
    let by_variable = warned(&[], &[("OPENVIKING_PLUGIN_DATA", cli_path)]).unwrap_or_default();
    assert!(
        by_variable.contains(desktop.to_str().unwrap()) && by_variable.contains("--host desktop"),
        "{by_variable:?}"
    );
    assert_eq!(warned(&["--host", "cli"], &[]), None);
    let both = [("OPENVIKING_PLUGIN_DATA", cli_path)];
    assert_eq!(warned(&["--host", "cli"], &both), None);
    assert_eq!(warned(&["--host", "all"], &both), None);
    let in_cli = [("ANTIGRAVITY_CONVERSATION_ID", "in-cli")];
    assert_eq!(warned(&[], &in_cli), None);
}
