//! `ov-agy import`: which conversations of agy it offers, what it says about the others, and what
//! it sends with `--yes`.
#![cfg(unix)]

use super::learned::{shown, Archive, End, Setup, HOUR_MS, RATE_LIMIT};
use super::retry::{squeezed, HURRY, TOO_LONG};
use super::*;

const MINUTE: Duration = Duration::from_mins(1);
const DAY: Duration = Duration::from_hours(24);

/// A machine with agy's CLI, where the plugin has run, and a server.
struct Machine {
    setup: Setup,
    index: rusqlite::Connection,
}

impl Machine {
    async fn new() -> Self {
        let setup = Setup::new().await;
        let product = setup.home.path().join(".gemini/antigravity-cli");
        fs::create_dir_all(product.join("brain")).unwrap();
        let index = rusqlite::Connection::open(product.join("conversation_summaries.db")).unwrap();
        index
            .execute_batch(
                "CREATE TABLE conversation_summaries (conversation_id text, title text, \
                 workspace_uris text, parent_conversation_id text)",
            )
            .unwrap();
        fs::create_dir_all(setup.cli.join("state")).unwrap();
        fs::write(setup.cli.join("last-capture.json"), "{}").unwrap();
        Self { setup, index }
    }

    fn home(&self) -> &Path {
        self.setup.home.path()
    }

    fn product(&self) -> PathBuf {
        self.home().join(".gemini/antigravity-cli")
    }

    fn state_file(&self, id: &str) -> PathBuf {
        self.setup.cli.join(format!("state/{id}.json"))
    }

    fn folder(&self, name: &str) -> PathBuf {
        let folder = self.home().join(name);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// A transcript whose last change is `age` ago, in which the user said `prompts`.
    fn transcript(&self, id: &str, age: Duration, prompts: &[&str]) {
        let file = self.transcript_file(id);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let steps = prompts.iter().enumerate().flat_map(|(turn, prompt)| {
            let step = turn as u64 * 2;
            [
                json!({"step_index": step, "source": "USER_EXPLICIT", "type": "USER_INPUT",
                    "status": "DONE", "created_at": "2026-08-01T10:00:00Z",
                    "content": format!("<USER_REQUEST>{prompt}</USER_REQUEST>")}),
                json!({"step_index": step + 1, "source": "MODEL", "type": "PLANNER_RESPONSE",
                    "status": "DONE", "created_at": "2026-08-01T10:00:05Z",
                    "content": "Done."}),
            ]
        });
        write_transcript(&file, &steps.collect::<Vec<_>>());
        let file = fs::File::options().append(true).open(file).unwrap();
        file.set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    }

    fn transcript_file(&self, id: &str) -> PathBuf {
        let logs = self.product().join("brain").join(id);
        logs.join(".system_generated/logs/transcript_full.jsonl")
    }

    /// What agy's index says about a conversation.
    fn indexed(&self, id: &str, title: &str, folders: &[&Path], parent: &str) {
        let folders: Vec<String> = folders
            .iter()
            .map(|folder| format!("file://{}", folder.display()))
            .collect();
        self.index
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4)",
                [id, title, &json!(folders).to_string(), parent],
            )
            .unwrap();
    }

    /// An old conversation in `folder`.
    fn conversation(&self, id: &str, folder: &Path, days: u32, prompts: &[&str]) {
        self.transcript(id, DAY * days, prompts);
        self.indexed(id, &format!("title of {id}"), &[folder], "");
    }

    /// The plugin's own look at idle conversations, as the start of a session runs it.
    fn sweep(&self) {
        let app = self.folder("app");
        let data = [("OPENVIKING_PLUGIN_DATA", self.setup.cli.to_str().unwrap())];
        let output = self
            .setup
            .run("sweep", &["--cwd", app.to_str().unwrap()], &data);
        assert_eq!(output.exit_code, 0, "{}", output.stderr);
    }

    /// Two hours pass in which nothing happens to a conversation.
    fn make_idle(&self, id: &str) {
        let mut state = state(self, id);
        state["updated_at_ms"] = json!(now_ms() - 2 * HOUR_MS);
        fs::write(self.state_file(id), state.to_string()).unwrap();
    }

    fn import(&self, args: &[&str]) -> CommandOutput {
        self.import_with(args, &[])
    }

    fn import_with(&self, args: &[&str], envs: &[(&str, &str)]) -> CommandOutput {
        let envs = [&[(HURRY, "20")], envs].concat();
        self.setup.run("import", args, &envs)
    }
}

/// The ids in the rows of what comes next, in order.
fn offered(output: &CommandOutput) -> Vec<&str> {
    let rows = output.stdout.split_once("Next, the oldest first:\n");
    let rows = rows.map_or("", |(_, rest)| rest.split("\n\n").next().unwrap());
    rows.lines()
        .map(|row| row.split_whitespace().next().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_preview_says_what_can_be_imported_and_sends_nothing() {
    let machine = Machine::new().await;
    let app = machine.folder("work/app");
    let notes = machine.folder("work/notes");
    machine.conversation("newer", &notes, 3, &["Rename it"]);
    machine.conversation("older", &app, 40, &["Fix the login", "And the logout"]);
    // What cannot be imported, one more of each kind than of the one before.
    machine.conversation("gone", &machine.home().join("work/gone"), 5, &["x"]);
    for id in ["nowhere", "unknown"] {
        machine.transcript(id, DAY, &["x"]);
    }
    machine.indexed("nowhere", "no folder", &[], "");
    for id in ["sub1", "sub2", "sub3"] {
        machine.transcript(id, DAY, &["x"]);
        machine.indexed(id, "a task", &[&app], "older");
    }
    for id in ["run1", "run2", "run3", "run4"] {
        machine.transcript(id, MINUTE * 29, &["x"]);
        machine.indexed(id, "running", &[&app], "");
    }
    // The plugin has seen this one, and this directory holds no conversation.
    machine.conversation("captured", &app, 9, &["x"]);
    fs::write(machine.state_file("captured"), "{}").unwrap();
    fs::create_dir_all(machine.product().join("brain/empty")).unwrap();

    let before = machine.setup.files();
    let output = machine.import_with(&[], &[("OPENVIKING_PEER_ID", "of-the-user")]);
    assert_eq!(output.exit_code, 0, "{}", output.stderr);
    let text = &output.stdout;
    for line in [
        "12 conversations of agy on this machine were never captured.",
        "      1  ~/work/app, 4 messages, 1 KB",
        "      1  ~/work/notes, 2 messages, 1 KB",
        "      1  ran in a folder that does not exist any more",
        "      2  ran in no folder that agy knows of",
        "      3  of a subagent",
        "      4  changed in the last 30 minutes",
    ] {
        assert!(text.lines().any(|found| found == line), "{line}\n{text}");
    }
    assert_eq!(offered(&output), ["older", "newer"]);
    let row = |id: &str| text.lines().find(|line| line.trim().starts_with(id));
    let row = row("older").unwrap();
    let words: Vec<&str> = row.split_whitespace().collect();
    assert_eq!(
        words.join(" "),
        "older 40d ago 4 messages, 1 KB title of older"
    );
    assert!(text.ends_with(" import --limit 5 --yes\n"), "{text}");

    assert_eq!(machine.setup.store.take_requests(), ["GET fs/tree"]);
    assert_eq!(machine.setup.files(), before, "it must not write");
}

/// The server knows a conversation of which this machine has lost the state, also under the name
/// that the official plugin gives it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_server_has_or_has_nothing_to_send_is_left_out() {
    let machine = Machine::new().await;
    let app = machine.folder("app");
    let off = machine.folder("off");
    fs::create_dir_all(off.join(".openviking")).unwrap();
    let no_capture = json!({"capture": {"enabled": false}}).to_string();
    fs::write(off.join(".openviking/config.json"), no_capture).unwrap();
    machine.conversation("ours", &app, 9, &["x"]);
    machine.conversation("official", &app, 8, &["x"]);
    machine.conversation("private", &app, 7, &["#nomem the salary"]);
    machine.conversation("partly", &app, 6, &["#nomem the salary", "Fix it"]);
    machine.conversation("off", &off, 5, &["x"]);
    machine.conversation("bypassed", &app, 4, &["x"]);
    for session in ["agy-ours", "ag-official", "cc-partly"] {
        machine.setup.store.session(session, Vec::new());
    }

    let envs = [("OPENVIKING_BYPASS_SESSION_PATTERNS", "bypassed")];
    let output = machine.import_with(&[], &envs);
    assert_eq!(offered(&output), ["partly"], "{output:?}");
    for line in [
        "      1  ~/app, 2 messages, 1 KB",
        "      2  ran where the plugin captures nothing",
        "      2  already on the server",
        "      1  with nothing to capture",
    ] {
        let mut lines = output.stdout.lines();
        assert!(lines.any(|found| found == line), "{line}\n{output:?}");
    }

    machine.setup.store.session("agy-partly", Vec::new());
    for args in [&[][..], &["--yes"]] {
        let output = machine.import_with(args, &envs);
        assert_eq!((output.exit_code, output.stderr.as_str()), (0, ""));
        let nothing = "6 conversations of agy on this machine were never captured.\n\nLeft out:\n";
        assert!(output.stdout.starts_with(nothing), "{output:?}");
        assert!(!output.stdout.contains(" import "), "{output:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_a_number_or_ids_narrow_it_down_and_are_in_the_printed_command() {
    let machine = Machine::new().await;
    let app = machine.folder("my work/app");
    let inner = machine.folder("my work/app/inner");
    let apple = machine.folder("my work/apple");
    for (id, folder, days) in [("a1", &app, 9), ("a2", &inner, 8), ("b1", &apple, 7)] {
        machine.conversation(id, folder, days, &["x"]);
    }
    machine.conversation("seen", &app, 6, &["x"]);
    fs::write(machine.state_file("seen"), "{}").unwrap();
    let command = |output: &CommandOutput| {
        let last = output.stdout.lines().last().unwrap().trim().to_string();
        last.split_once(" import ").unwrap().1.to_string()
    };

    // The folder can be a link to the one that agy noted.
    let link = machine.home().join("link");
    std::os::unix::fs::symlink(&app, &link).unwrap();
    for folder in [&app, &link] {
        let folder = folder.to_str().unwrap();
        let output = machine.import(&["--folder", folder]);
        assert_eq!(offered(&output), ["a1", "a2"], "{output:?}");
        assert!(output.stdout.starts_with("2 conversations "), "{output:?}");
        let quoted = if folder.contains(' ') { "'" } else { "" };
        let expected = format!("--folder {quoted}{folder}{quoted} --limit 5 --yes");
        assert_eq!(command(&output), expected);
    }

    let output = machine.import(&["--limit", "2"]);
    assert_eq!(offered(&output), ["a1", "a2"]);
    assert!(output.stdout.starts_with("3 conversations "), "{output:?}");
    assert_eq!(command(&output), "--limit 2 --yes");

    // The session's name is as good as the id, and the order is that of their age.
    let output = machine.import(&["b1", "agy-a1"]);
    assert_eq!(offered(&output), ["a1", "b1"]);
    assert_eq!(command(&output), "b1 agy-a1 --yes");

    for (args, reason) in [
        (
            &["a1", "c9"][..],
            "agy has no conversation c9 on this machine",
        ),
        (&["a1", "agy-seen"][..], "the plugin has already seen seen"),
        (
            &["--folder", "/no/such"][..],
            "--folder /no/such: No such file or directory",
        ),
        (&["a1", "--limit", "3"][..], "cannot be used with"),
    ] {
        let output = machine.import(args);
        assert_eq!(output.exit_code, 2, "{args:?} {output:?}");
        assert!(output.stderr.contains(reason), "{args:?} {output:?}");
        assert_eq!(output.stdout, "", "{args:?}");
    }
}

/// Neither a server that does not answer nor an index that cannot be read may look like a machine
/// without old conversations.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_is_not_reported_as_nothing_to_import() {
    let machine = Machine::new().await;
    machine.conversation("a1", &machine.folder("app"), 9, &["x"]);
    let run = |envs: &[(&str, &str)]| machine.import_with(&[], envs);
    let nowhere = [
        ("OPENVIKING_URL", "http://127.0.0.1:9"),
        ("OPENVIKING_API_KEY", "k"),
    ];
    let unanswered = "http://127.0.0.1:9 could not be asked which conversations it has: ";
    let off = [("OPENVIKING_MEMORY_ENABLED", "0")];
    for (envs, reason) in [
        (&nowhere[..], unanswered),
        (&off[..], "the plugin is off: "),
    ] {
        let output = run(envs);
        assert_eq!(output.exit_code, 1, "{output:?}");
        assert!(output.stderr.contains(reason), "{output:?}");
        assert_eq!(output.stdout, "");
    }

    // Another product of agy is not affected by an index that cannot be read.
    let desktop = machine.home().join(".gemini/antigravity");
    fs::create_dir_all(desktop.join("brain")).unwrap();
    fs::create_dir_all(desktop.join("plugin_data/openviking")).unwrap();
    fs::write(
        desktop.join("plugin_data/openviking/last-capture.json"),
        "{}",
    )
    .unwrap();
    let output = run(&[]);
    assert_eq!(output.exit_code, 1, "{output:?}");
    assert_eq!(offered(&output), ["a1"]);
    let index = desktop.join("conversation_summaries.db");
    let unread = format!(
        "Not counted: those in ~/.gemini/antigravity: agy has no index at {}.",
        index.display()
    );
    assert!(
        output.stdout.lines().any(|line| line == unread),
        "{output:?}"
    );

    let yes = machine.import(&["--yes"]);
    assert_eq!(yes.exit_code, 1, "{yes:?}");
    let start = format!("{unread}\nImporting 1 conversation:\n");
    assert!(yes.stdout.starts_with(&start), "{yes:?}");
    assert!(yes.stdout.ends_with("\n1 extracted.\n"), "{yes:?}");

    // A product where the plugin has never run has no place for the state.
    fs::remove_dir_all(desktop.join("plugin_data")).unwrap();
    let output = run(&[]);
    assert_eq!(output.exit_code, 0, "{output:?}");
    let not_yet = "Not counted: those in ~/.gemini/antigravity, where the plugin has not run yet.";
    assert!(
        output.stdout.lines().any(|line| line == not_yet),
        "{output:?}"
    );
}

// ── What `--yes` does ──────────────────────────────────────────────────────

/// `user: Fix it` for each message that a session was sent.
fn said(machine: &Machine, session: &str) -> Vec<String> {
    let messages = machine.setup.store.messages(session);
    let said = messages.iter().map(|message| {
        let role = message["role"].as_str().unwrap();
        format!("{role}: {}", message["parts"][0]["text"].as_str().unwrap())
    });
    said.collect()
}

/// The requests since the last call, without their bodies.
fn requests(machine: &Machine) -> Vec<String> {
    let requests = machine.setup.store.take_requests().into_iter();
    requests
        .map(|request| request.split(" {").next().unwrap().to_string())
        .collect()
}

/// What was sent of the conversation `a<n>`.
fn said_in(machine: &Machine, n: usize) -> Vec<String> {
    said(machine, &format!("agy-a{n}"))
}

fn state(machine: &Machine, id: &str) -> Value {
    serde_json::from_str(&fs::read_to_string(machine.state_file(id)).unwrap()).unwrap()
}

/// The server gets the next conversation only when it is done with the one before. Afterwards the
/// conversations are like those that their hooks captured.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_after_the_other_is_sent_and_extracted() {
    let machine = Machine::new().await;
    let app = machine.folder("app");
    machine.conversation("a2", &app, 9, &["Rename it"]);
    machine.conversation("a1", &app, 40, &["Fix the login", "And the logout"]);
    machine.conversation("a3", &app, 3, &["Later"]);

    let output = machine.import(&["--limit", "2", "--yes"]);
    assert_eq!((output.exit_code, output.stderr.as_str()), (0, ""));
    let expected = "\
Importing 2 of 3 conversations, the oldest first:
redactSecrets is off: keys and passwords in them are sent as they are.
  a1                                    sent 4 messages
  a1                                    archive_001  2 added, 1 changed
  a2                                    sent 2 messages
  a2                                    archive_001  2 added, 1 changed

2 extracted, 1 left. Go on with the rest:
  <ov-agy> import --limit 2 --yes
";
    assert_eq!(shown(&output), expected);
    let of = |id: &str| {
        [
            format!("POST sessions/agy-{id}/messages/batch"),
            format!("PATCH sessions/agy-{id}/config"),
            format!("POST sessions/agy-{id}/commit"),
            // The first answer is that it still runs.
            format!("GET fs/tree agy-{id}"),
            format!("GET fs/tree agy-{id}"),
            format!("GET content/read agy-{id}/archive_001/memory_diff.json"),
        ]
    };
    let expected = [&["GET fs/tree".to_string()][..], &of("a1"), &of("a2")].concat();
    assert_eq!(requests(&machine), expected);
    let turns = [
        "user: Fix the login",
        "assistant: Done.",
        "user: And the logout",
        "assistant: Done.",
    ];
    assert_eq!(said(&machine, "agy-a1"), turns);
    for message in machine.setup.store.messages("agy-a1") {
        let said_at = message["created_at"].as_str().unwrap();
        assert!(said_at.starts_with("2026-08-01T10:00:0"), "{message}");
    }

    // Its next turn goes the usual way, and nothing else of it.
    let transcript = machine.transcript_file("a1");
    let state = state(&machine, "a1");
    assert_eq!(state["workspace"], app.to_str().unwrap());
    assert_eq!(state["transcript_path"], transcript.to_str().unwrap());
    assert_eq!(state["total_captured_turns"], 4);
    assert_eq!(state["uncommitted_turns"], 0);
    let prompts = ["Fix the login", "And the logout", "And the title"];
    machine.transcript("a1", Duration::ZERO, &prompts);
    let args = ["--conversation-id", "a1", "--cwd", app.to_str().unwrap()];
    let data = [(
        "OPENVIKING_PLUGIN_DATA",
        machine.setup.cli.to_str().unwrap(),
    )];
    let output = machine.setup.run("worker", &args, &data);
    assert_eq!(output.exit_code, 0, "{}", output.stderr);
    let more = ["user: And the title", "assistant: Done."];
    assert_eq!(said(&machine, "agy-a1"), [&turns[..], &more].concat());

    // The rest, in the way that was printed.
    let output = machine.import(&["--limit", "2", "--yes"]);
    assert_eq!((output.exit_code, output.stderr.as_str()), (0, ""));
    let shown = squeezed(&shown(&output));
    assert!(shown.starts_with("Importing 1 conversation:\n"), "{shown}");
    assert!(shown.ends_with("\n\n1 extracted.\n"), "{shown}");
    let output = machine.import(&["--yes"]);
    let nothing = "0 conversations of agy on this machine were never captured.\n";
    assert_eq!(output.stdout, nothing);
}

/// A machine with the conversations `a1`, `a2`, … in the folder `app`, `a1` being the oldest. Each
/// has a message of the user and the answer.
async fn with_conversations(count: u32) -> Machine {
    let machine = Machine::new().await;
    let app = machine.folder("app");
    for n in 1..=count {
        machine.conversation(&format!("a{n}"), &app, 40 - n, &["Fix it"]);
    }
    machine
}

/// The rows about its conversations, without the space that lines them up.
fn rows(output: &CommandOutput) -> Vec<String> {
    let lines = output.stdout.lines().filter(|line| line.starts_with("  a"));
    lines
        .map(|line| squeezed(line).trim().to_string())
        .collect()
}

/// What it says after the rows.
fn end(output: &CommandOutput) -> String {
    let shown = squeezed(&shown(output));
    shown.split_once("\n\n").unwrap().1.to_string()
}

/// A failure that the next one would run into as well ends it, any other only twice in a row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_ends_when_the_next_one_would_fail_too() {
    const WORKED: &str = "2 added, 1 changed";
    const LIMITED: &str = "failed: rate limit (429)";
    const CUT_OFF: &str = "failed: model output limit";
    let [ok, limited, cut_off] = [
        End::Extracted,
        End::Failed(RATE_LIMIT),
        End::Failed(TOO_LONG),
    ];
    let lasting = "1 failed, 3 left. It stopped because the next one would fail for the same \
                   reason. When that is solved, go on with the rest:\n\
                   <ov-agy> import --limit 5 --yes\n";
    let twice = "1 extracted, 2 failed, 1 left. It stopped after two failures in a row. When that \
                 is solved, go on with the rest:\n<ov-agy> import --limit 5 --yes\n";
    for (ends, endings, said) in [
        ([limited, ok, ok, ok], &[LIMITED][..], lasting),
        (
            [ok, cut_off, cut_off, ok],
            &[WORKED, CUT_OFF, CUT_OFF],
            twice,
        ),
        (
            [cut_off, ok, cut_off, ok],
            &[CUT_OFF, WORKED, CUT_OFF, WORKED],
            "2 extracted, 2 failed.\n",
        ),
    ] {
        let machine = with_conversations(4).await;
        for (n, end) in ends.into_iter().enumerate() {
            let session = format!("agy-a{}", n + 1);
            machine.setup.store.on_commit(&session, &[end]);
        }
        let output = machine.import(&["--yes"]);
        assert_eq!((output.exit_code, output.stderr.as_str()), (1, ""));
        let expected = (1..).zip(endings).flat_map(|(n, ending)| {
            [
                format!("a{n} sent 2 messages"),
                format!("a{n} archive_001 {ending}"),
            ]
        });
        assert_eq!(rows(&output), expected.collect::<Vec<_>>());
        let again = "The server can extract the failed ones again:\n<ov-agy> retry\n";
        assert_eq!(end(&output), format!("{said}{again}"));
        let sent = (1..=4).filter(|n| !said_in(&machine, *n).is_empty());
        assert_eq!(sent.count(), endings.len());
    }
}

/// The server commits a long conversation by itself while it is sent. All commits have to end, and
/// all have to work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_commit_of_a_conversation_counts() {
    let machine = with_conversations(2).await;
    let store = Arc::clone(&machine.setup.store);
    machine
        .setup
        .store
        .meanwhile("POST sessions/agy-a1/commit", move || {
            store.session("agy-a1", vec![Archive::running(0)]);
        });
    let ends = [End::Failed(TOO_LONG), End::Extracted];
    machine.setup.store.on_commit("agy-a1", &ends);
    let output = machine.import(&["--yes"]);
    assert_eq!((output.exit_code, output.stderr.as_str()), (1, ""));
    let expected = [
        "a1 sent 2 messages",
        "a1 archive_001 failed: model output limit",
        "a1 archive_002 2 added, 1 changed",
        "a2 sent 2 messages",
        "a2 archive_001 2 added, 1 changed",
    ];
    assert_eq!(rows(&output), expected);
    assert!(end(&output).starts_with("1 extracted, 1 failed.\n"));
}

/// What the server does not take at the moment goes out later without this command, and it stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_is_lost_gets_the_rest_later() {
    for (refused, row) in [
        (
            "POST sessions/agy-a1/messages",
            "a1 sent 0 messages; the rest waits in the offline queue and goes out by itself: HTTP \
             503: disk on fire ov-agy forget other --yes",
        ),
        (
            "POST sessions/agy-a1/commit",
            "a1 sent 2 messages; the rest waits in the offline queue and goes out by itself",
        ),
    ] {
        let machine = with_conversations(2).await;
        machine.setup.store.refuse(refused, 503);
        let output = machine.import(&["--yes"]);
        assert_eq!((output.exit_code, output.stderr.as_str()), (1, ""));
        assert_eq!(rows(&output), [row]);
        let said = "1 not finished, 1 left. When that has ended, go on with the rest:\n\
                    <ov-agy> import --limit 5 --yes\n";
        assert_eq!(end(&output), said);
        let requests = requests(&machine);
        assert!(!requests.iter().any(|r| r.contains("a2")), "{requests:?}");

        machine.setup.store.recover();
        machine.sweep();
        assert_eq!(said_in(&machine, 1), ["user: Fix it", "assistant: Done."]);
        let requests = self::requests(&machine);
        let commits = requests.iter().filter(|r| r.ends_with("a1/commit"));
        assert_eq!(commits.count(), 1, "{requests:?}");
    }
}

/// The sweep tries a commit again that the server did not take.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_that_is_refused_comes_later() {
    let machine = with_conversations(2).await;
    let store = &machine.setup.store;
    store.refuse("POST sessions/agy-a1/commit", 400);
    let output = machine.import(&["--yes"]);
    assert_eq!((output.exit_code, output.stderr.as_str()), (1, ""));
    let expected = [
        "a1 sent 2 messages",
        "a1 the server did not take the commit; the plugin tries that again later",
    ];
    assert_eq!(rows(&output), expected);
    assert!(end(&output).starts_with("1 not finished, 1 left. When that has ended, "));

    store.recover();
    store.take_requests();
    machine.make_idle("a1");
    machine.sweep();
    let commits = requests(&machine).into_iter();
    let commits = commits.filter(|r| r == "POST sessions/agy-a1/commit");
    assert_eq!(commits.count(), 1);
    assert_eq!(said_in(&machine, 1).len(), 2, "nothing is sent twice");
}

/// A conversation of which the server takes nothing is still one that was never captured.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_conversation_is_offered_again() {
    let machine = with_conversations(2).await;
    let store = &machine.setup.store;
    store.refuse("POST sessions/agy-a1/messages", 422);
    let output = machine.import(&["--yes"]);
    assert_eq!(output.exit_code, 1);
    let refused = format!(
        "ov-agy import: http://{}/store took nothing of a1: HTTP 422: disk on fire  ov-agy forget \
         other --yes\n",
        machine.setup.server.addr
    );
    assert_eq!(output.stderr, refused);
    assert_eq!(rows(&output), [] as [&str; 0]);
    let said = "2 left. When that is solved, go on with the rest:\n\
                <ov-agy> import --limit 5 --yes\n";
    assert_eq!(end(&output), said);
    assert!(!machine.state_file("a1").exists());
    assert_eq!(said_in(&machine, 2), [] as [String; 0]);

    store.recover();
    let output = machine.import(&["--yes"]);
    assert_eq!((output.exit_code, output.stderr.as_str()), (0, ""));
    assert_eq!(end(&output), "2 extracted.\n");
}

/// Nothing is sent when the plugin could not remember it, and what it cannot queue it sends later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_data_directory_that_cannot_be_written_stops_it() {
    let machine = with_conversations(2).await;
    let store = &machine.setup.store;
    let states = machine.setup.cli.join("state");
    fs::remove_dir(&states).unwrap();
    fs::write(&states, "").unwrap();
    let output = machine.import(&["--yes"]);
    assert_eq!(output.exit_code, 1);
    let start = "ov-agy import: a1 could not be sent: ";
    assert!(output.stderr.starts_with(start), "{output:?}");
    assert_eq!(output.stderr.lines().count(), 1, "{output:?}");
    assert!(end(&output).starts_with("2 left. When that is solved, "));
    assert_eq!(requests(&machine), ["GET fs/tree"]);

    fs::remove_file(&states).unwrap();
    let queue = machine.setup.cli.join("wal");
    fs::write(&queue, "").unwrap();
    store.refuse("POST sessions/agy-a1/messages", 503);
    let output = machine.import(&["--yes"]);
    assert_eq!((output.exit_code, output.stderr.as_str()), (1, ""));
    let row = rows(&output).join("\n");
    let start = "a1 the plugin tries it again later: ";
    assert!(row.starts_with(start) && row.len() > start.len(), "{row}");
    assert!(end(&output).starts_with("1 not finished, 1 left. When that has ended, "));

    fs::remove_file(&queue).unwrap();
    store.recover();
    machine.make_idle("a1");
    machine.sweep();
    assert_eq!(said_in(&machine, 1), ["user: Fix it", "assistant: Done."]);
}

/// One message that the server refuses for good costs only itself, but is no success.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_message_is_told() {
    let machine = with_conversations(2).await;
    let store = &machine.setup.store;
    store.refuse("POST sessions/agy-a1/messages/batch", 422);
    store.refuse(r#"POST sessions/agy-a1/messages {"role":"assistant""#, 422);
    let output = machine.import(&["--yes"]);
    assert_eq!((output.exit_code, output.stderr.as_str()), (1, ""));
    let row = "a1 sent 1 message; the server refused 1 more: HTTP 422: disk on fire ov-agy forget \
               other --yes";
    assert_eq!(rows(&output)[0], row);
    assert_eq!(end(&output), "2 extracted.\n");
    assert_eq!(said_in(&machine, 1), ["user: Fix it"]);
}

/// While it waits for one conversation, the user can go on with another.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_happens_meanwhile_is_left_to_the_plugin() {
    let machine = with_conversations(4).await;
    let (transcript, state) = (machine.transcript_file("a2"), machine.state_file("a3"));
    machine
        .setup
        .store
        .meanwhile("POST sessions/agy-a1/commit", move || {
            let file = fs::File::options().append(true).open(transcript).unwrap();
            file.set_modified(std::time::SystemTime::now()).unwrap();
            fs::write(state, "{}").unwrap();
        });
    let output = machine.import(&["--yes"]);
    assert_eq!((output.exit_code, output.stderr.as_str()), (0, ""));
    let expected = [
        "a1 sent 2 messages",
        "a1 archive_001 2 added, 1 changed",
        "a2 skipped: it goes on in agy",
        "a3 skipped: the plugin has captured it meanwhile",
        "a4 sent 2 messages",
        "a4 archive_001 2 added, 1 changed",
    ];
    assert_eq!(rows(&output), expected);
    assert_eq!(end(&output), "2 extracted, 2 skipped.\n");
    for n in [2, 3] {
        assert_eq!(said_in(&machine, n), [] as [String; 0]);
    }
    assert!(!machine.state_file("a2").exists());
}

/// With ids on the command line the printed command has those that are left, and only those are
/// sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_rest_of_the_given_ids_is_printed() {
    let machine = with_conversations(4).await;
    let store = &machine.setup.store;
    store.on_commit("agy-a2", &[End::Failed(RATE_LIMIT)]);
    let output = machine.import(&["a3", "a4", "agy-a2", "--yes"]);
    assert_eq!((output.exit_code, output.stderr.as_str()), (1, ""));
    assert_eq!(rows(&output).len(), 2, "{output:?}");
    let command = "\n<ov-agy> import a3 a4 --yes\n";
    assert!(end(&output).contains(command), "{output:?}");

    let output = machine.import(&["a3", "a4", "--yes"]);
    assert_eq!((output.exit_code, output.stderr.as_str()), (0, ""));
    assert_eq!(end(&output), "2 extracted.\n");
    assert_eq!(
        said_in(&machine, 1),
        [] as [String; 0],
        "nobody asked for it"
    );
}

/// The hooks would have used the settings of the conversation's folder and the user's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_settings_of_folder_and_user_apply() {
    let machine = Machine::new().await;
    let prompts = ["Log in with password=Harbor2024x", "#nomem the salary"];
    for (id, peer) in [("a1", "shop"), ("a2", "blog")] {
        let folder = machine.folder(peer);
        fs::create_dir_all(folder.join(".openviking")).unwrap();
        let config = json!({"peer": {"id": peer}}).to_string();
        fs::write(folder.join(".openviking/config.json"), config).unwrap();
        machine.conversation(id, &folder, 9, &prompts);
    }
    let envs = [("OPENVIKING_REDACT_SECRETS", "1")];
    let output = machine.import_with(&["--yes"], &envs);
    assert_eq!((output.exit_code, output.stderr.as_str()), (0, ""));
    assert!(!output.stdout.contains("redactSecrets"), "{output:?}");
    for (n, peer) in [(1, "shop"), (2, "blog")] {
        let messages = machine.setup.store.messages(&format!("agy-a{n}"));
        assert_eq!(messages.len(), 2, "{messages:?}");
        for message in &messages {
            assert_eq!(message["peer_id"], peer);
        }
        let clean = "user: Log in with password=[REDACTED]";
        assert_eq!(said_in(&machine, n)[0], clean);
    }
}

/// Nobody knows on which branch an old conversation ran. The one checked out today says nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_tag_names_the_branch_of_today() {
    let machine = with_conversations(1).await;
    let git = machine.folder("app/.git");
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let envs = [("OPENVIKING_EVENT_TAGS", "team=core,branch={branch}")];
    let tags = |requests: Vec<String>| {
        let config = "PATCH sessions/agy-a1/config ";
        let request = requests.iter().find(|r| r.starts_with(config)).unwrap();
        let body = &request[request.find('{').unwrap()..];
        let body: Value = serde_json::from_str(body).unwrap();
        body["memory_extraction_config"]["events"]["tags"].clone()
    };
    let output = machine.import_with(&["--yes"], &envs);
    assert_eq!(output.exit_code, 0, "{output:?}");
    let requests = machine.setup.store.take_requests();
    assert_eq!(tags(requests), json!(["team=core"]));

    // What the conversation does from now on has the branch.
    machine.transcript("a1", Duration::ZERO, &["Fix it", "And test it"]);
    let app = machine.folder("app");
    let args = ["--conversation-id", "a1", "--cwd", app.to_str().unwrap()];
    let data = (
        "OPENVIKING_PLUGIN_DATA",
        machine.setup.cli.to_str().unwrap(),
    );
    let output = machine.setup.run("worker", &args, &[data, envs[0]]);
    assert_eq!(output.exit_code, 0, "{output:?}");
    let requests = machine.setup.store.take_requests();
    assert_eq!(tags(requests), json!(["team=core", "branch=main"]));
}

/// The last step of a conversation that broke off has no result and never gets one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_that_broke_off_is_sent_to_its_last_step() {
    let machine = Machine::new().await;
    machine.conversation("a1", &machine.folder("app"), 9, &["Fix it"]);
    let file = machine.transcript_file("a1");
    let mut steps = fs::read_to_string(&file).unwrap();
    let call = json!({"step_index": 2, "source": "MODEL", "type": "PLANNER_RESPONSE",
        "status": "DONE", "created_at": "2026-08-01T10:00:09Z", "content": "One more look.",
        "tool_calls": [{"name": "run_command", "args": {"CommandLine": "make"}}]});
    steps = format!("{steps}{call}\n");
    fs::write(&file, steps).unwrap();
    let file = fs::File::options().append(true).open(file).unwrap();
    file.set_modified(std::time::SystemTime::now() - DAY)
        .unwrap();

    // The user can have set another time after which the plugin commits an idle conversation.
    let envs = [("OPENVIKING_COMMIT_IDLE_SECONDS", "0")];
    let output = machine.import_with(&[], &envs);
    assert!(output.stdout.contains(" 3 messages, "), "{output:?}");
    let output = machine.import_with(&["--yes"], &envs);
    assert_eq!(rows(&output)[0], "a1 sent 3 messages");
    let last = said_in(&machine, 1).pop().unwrap();
    assert_eq!(last, "assistant: One more look.");
}

/// The server goes on with what takes too long, or with what it says nothing about.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_extraction_without_an_end_is_left_to_the_server() {
    for (status, hurry, row) in [
        (
            None,
            "600",
            "a1 not finished after 30 minutes; the server goes on with it",
        ),
        (
            Some(500),
            "200",
            "a1 the server has not said for 2 minutes how far it is, and may go on with it: HTTP \
             500: disk on fire ov-agy forget other --yes",
        ),
        (
            Some(404),
            "200",
            "a1 the server has not said for 2 minutes how far it is, and may go on with it: there \
             is no commit of agy-a1",
        ),
    ] {
        let machine = with_conversations(2).await;
        let store = &machine.setup.store;
        store.on_commit("agy-a1", &[End::Never]);
        if let Some(status) = status {
            store.refuse("GET fs/tree agy-a1", status);
        }
        let output = machine.import_with(&["--yes"], &[(HURRY, hurry)]);
        assert_eq!((output.exit_code, output.stderr.as_str()), (1, ""), "{row}");
        assert_eq!(rows(&output), ["a1 sent 2 messages", row]);
        assert!(end(&output).starts_with("1 not finished, 1 left. When that has ended, "));
        assert_eq!(said_in(&machine, 2), [] as [String; 0]);
    }
}

/// The user can stop it at any time. What it was sending goes out with the next sweep, as the
/// settings of its folder say.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_import_is_finished_by_the_sweep() {
    let machine = with_conversations(2).await;
    let config = machine.folder("app/.openviking").join("config.json");
    fs::write(config, json!({"peer": {"id": "shop"}}).to_string()).unwrap();
    let store = &machine.setup.store;
    let sending = "POST sessions/agy-a1/messages";
    store.unanswered.lock().unwrap().push(sending.to_string());
    let (told, arrived) = std::sync::mpsc::channel();
    store.meanwhile(sending, move || told.send(()).unwrap());
    let envs = machine.setup.home.envs(&[("PLUGIN_ROOT", "")]);
    let mut import = ov_agy_cmd(&["import", "--yes"], &envs).spawn().unwrap();
    arrived.recv_timeout(Duration::from_secs(20)).unwrap();
    import.kill().unwrap();
    import.wait().unwrap();

    store.recover();
    store.take_requests();
    machine.make_idle("a1");
    machine.sweep();
    assert_eq!(said_in(&machine, 1), ["user: Fix it", "assistant: Done."]);
    for message in store.messages("agy-a1") {
        assert_eq!(message["peer_id"], "shop");
    }
    let requests = requests(&machine);
    let is_commit = |request: &&String| request.contains("/commit");
    let commits: Vec<_> = requests.iter().filter(is_commit).collect();
    assert_eq!(commits, ["POST sessions/agy-a1/commit as shop"]);
    let output = machine.import(&[]);
    assert_eq!(offered(&output), ["a2"]);
}
