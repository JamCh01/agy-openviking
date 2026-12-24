//! Updates of the plugin: a new conversation looks for a newer version in the background and tells
//! the user about it, and `ov-agy update` installs it, as the check does with `updates: auto`.
//! GitHub and agy are made up. This agy does what CLI 1.6.4 does: it clones the tag it is given and
//! replaces the plugin's folder with it. Everything starts through the launcher, as in agy.
#![cfg(unix)]

use super::*;
use fs4::fs_std::FileExt;
use sha2::Digest;
use std::os::unix::fs::{symlink, PermissionsExt};

const CURRENT: &str = env!("CARGO_PKG_VERSION");
const REPOSITORY: &str = "https://github.com/JamCh01/agy-openviking";
const UPDATE: &str = "`~/.gemini/config/plugins/openviking/scripts/ov-agy update` in a terminal";
const HOUR_MS: u64 = 60 * 60 * 1000;
const DAY_MS: u64 = 24 * HOUR_MS;

/// A version after this one: the next minor version, or the next major one.
fn later(part: usize) -> String {
    let mut numbers: Vec<u64> = CURRENT.split('.').map(|n| n.parse().unwrap()).collect();
    numbers[part] += 1;
    numbers[part + 1..].fill(0);
    let numbers: Vec<String> = numbers.iter().map(u64::to_string).collect();
    numbers.join(".")
}

/// The next minor version, which the made-up GitHub has as a tag.
fn next() -> String {
    later(1)
}

fn archive(version: &str) -> String {
    let system = match std::env::consts::OS {
        "macos" => "apple-darwin",
        _ => "unknown-linux-musl",
    };
    format!(
        "ov-agy-v{version}-{}-{system}.tar.gz",
        std::env::consts::ARCH
    )
}

fn write_program(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

// ── GitHub ────────────────────────────────────────────────────────────────

/// The releases of the repository, on the server that is also `OpenViking`.
struct GitHub {
    url: String,
    newest: Arc<Mutex<Option<String>>>,
    /// The files of the releases, by their path below `releases/download`.
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    /// The method and path of each request.
    asked: Arc<Mutex<Vec<String>>>,
    /// The headers of all of them.
    headers: Arc<Mutex<Vec<HeaderMap>>>,
    /// Keeps the answers back while it is set.
    is_slow: Arc<AtomicBool>,
    _server: SpawnedServer,
}

impl GitHub {
    async fn start() -> Self {
        let newest = Arc::new(Mutex::new(Some(CURRENT.to_string())));
        let files: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let headers: Arc<Mutex<Vec<HeaderMap>>> = Arc::default();
        let is_slow: Arc<AtomicBool> = Arc::default();
        let shared = (
            newest.clone(),
            files.clone(),
            asked.clone(),
            headers.clone(),
        );
        let wait = is_slow.clone();
        let answer =
            move |method: axum::http::Method, AxumPath(path): AxumPath<String>, sent: HeaderMap| {
                let (newest, files, asked, headers) = &shared;
                asked.lock().unwrap().push(format!("{method} {path}"));
                headers.lock().unwrap().push(sent);
                let reply = if path == "latest" {
                    let page = newest.lock().unwrap().as_ref().map_or_else(
                        || "/releases/none".to_string(),
                        |version| format!("/releases/tag/v{version}"),
                    );
                    axum::response::Redirect::to(&page).into_response()
                } else if path.starts_with("tag/") {
                    "The page of the release".into_response()
                } else {
                    let file = path.strip_prefix("download/").unwrap_or_default();
                    match files.lock().unwrap().get(file) {
                        Some(bytes) => bytes.clone().into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                };
                let wait = wait.clone();
                async move {
                    while wait.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    reply
                }
            };
        let routes = Router::new().route("/releases/{*path}", get(answer));
        let server = spawn_mock_ov_server_with(Arc::default(), routes).await;
        Self {
            url: format!("http://{}", server.addr),
            newest,
            files,
            asked,
            headers,
            is_slow,
            _server: server,
        }
    }

    /// Publishes a version whose program is this shell script, and which answers `--version`.
    fn publish(&self, version: &str, script: &str) {
        let temp = TempDir::new().unwrap();
        write_program(&temp.path().join("ov-agy"), script);
        let file = temp.path().join("archive");
        let packed = Command::new("tar")
            .arg("-C")
            .arg(temp.path())
            .arg("-czf")
            .arg(&file)
            .arg("ov-agy")
            .status()
            .unwrap();
        assert!(packed.success());
        let bytes = fs::read(&file).unwrap();
        let digest = hex::encode(sha2::Sha256::digest(&bytes));
        let list = format!("{digest}  {}\n", archive(version));
        self.put(version, &archive(version), &bytes);
        self.put(version, "checksums.txt", list.as_bytes());
        *self.newest.lock().unwrap() = Some(version.to_string());
    }

    fn put(&self, version: &str, name: &str, bytes: &[u8]) {
        let path = format!("v{version}/{name}");
        self.files.lock().unwrap().insert(path, bytes.to_vec());
    }

    /// What it was asked for since the last call.
    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }
}

// ── The machine ───────────────────────────────────────────────────────────

/// What agy does with `plugin install <repository>/tree/<tag>`. A file in the home directory makes
/// it fail or do nothing.
const AGY: &str = r#"
echo "$*" >>"$HOME/agy.log"
env | grep -E '^(PLUGIN_|ANTIGRAVITY_|GIT_DIR|AGY_)' >>"$HOME/agy.log"
[ "$(pwd -P)" = "$(cd "$HOME" && pwd -P)" ] || pwd >>"$HOME/agy.log"
echo 'Cloning plugin'
if [ -e "$HOME/agy-fails" ]; then
    printf 'Error: git clone failed, output: Cloning\nfatal: no space left\n\n' >&2
    exit 1
fi
[ -e "$HOME/agy-idles" ] && exit 0
plugins="$HOME/.gemini/config/plugins"
git clone -q --depth 1 --branch "${3##*/tree/}" "file://$HOME/github" "$plugins/.install-1" || exit 1
rm -rf "$plugins/openviking"
mv "$plugins/.install-1" "$plugins/openviking"
"#;

/// What the program of a newer version does here.
fn answers(version: &str) -> String {
    format!("echo ov-agy {version}")
}

/// A machine on which agy has installed the plugin from the tag of this version. The CLI and the
/// desktop app have both run it.
struct Machine {
    temp: TempDir,
    github: GitHub,
}

impl Machine {
    async fn new() -> Self {
        let machine = Self {
            temp: TempDir::new().unwrap(),
            github: GitHub::start().await,
        };
        write_program(&machine.path("tools/agy"), AGY);
        let source = machine.path("github");
        for script in ["ov-agy", "fetch-binary.sh"] {
            let own = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("scripts")
                .join(script);
            fs::create_dir_all(source.join("scripts")).unwrap();
            fs::copy(own, source.join("scripts").join(script)).unwrap();
        }
        machine.git(&source, &["init", "-q"]);
        for version in [CURRENT.to_string(), next()] {
            machine.tag(&version);
        }
        let plugins = machine.path(".gemini/config/plugins");
        fs::create_dir_all(&plugins).unwrap();
        let (url, tag) = (
            format!("file://{}", source.display()),
            format!("v{CURRENT}"),
        );
        let clone = [
            "clone",
            "-q",
            "--depth",
            "1",
            "--branch",
            &tag,
            &url,
            "openviking",
        ];
        machine.git(&plugins, &clone);
        for product in ["antigravity-cli", "antigravity"] {
            let program = machine.program(product, CURRENT);
            fs::create_dir_all(program.parent().unwrap()).unwrap();
            if fs::hard_link(ov_agy_bin(), &program).is_err() {
                fs::copy(ov_agy_bin(), &program).unwrap();
            }
        }
        fs::create_dir(machine.path("workspace")).unwrap();
        machine.set(&json!({}));
        machine
    }

    fn path(&self, below_home: &str) -> PathBuf {
        // agy gives its hooks the real path.
        fs::canonicalize(self.temp.path()).unwrap().join(below_home)
    }

    fn root(&self) -> PathBuf {
        self.path(".gemini/config/plugins/openviking")
    }

    fn data(&self, product: &str) -> PathBuf {
        self.path(&format!(".gemini/{product}/plugin_data/openviking"))
    }

    fn program(&self, product: &str, version: &str) -> PathBuf {
        self.data(product)
            .join("bin")
            .join(format!("ov-agy-v{version}"))
    }

    /// The names in a product's directory of programs.
    fn programs(&self, product: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.data(product).join("bin"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn git(&self, dir: &Path, args: &[&str]) {
        let done = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args([
                "-c",
                "init.defaultBranch=main",
                "-c",
                "advice.detachedHead=false",
            ])
            .args(args)
            .current_dir(dir)
            .env("HOME", self.temp.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .status()
            .unwrap();
        assert!(done.success(), "git {args:?}");
    }

    /// Tags a commit of the repository that has this version in its manifest.
    fn tag(&self, version: &str) {
        let source = self.path("github");
        let manifest = source.join(".antigravity-plugin/plugin.json");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        let body = json!({"name": "openviking", "version": version});
        fs::write(manifest, body.to_string()).unwrap();
        self.git(&source, &["add", "-A"]);
        self.git(&source, &["commit", "-q", "-m", version]);
        self.git(&source, &["tag", &format!("v{version}")]);
    }

    /// The user's settings of the plugin.
    fn set(&self, plugin: &Value) {
        let conf = json!({"url": self.github.url, "api_key": "key",
            "plugin": {"antigravity": plugin}});
        fs::create_dir_all(self.path(".openviking")).unwrap();
        fs::write(self.path(".openviking/ovcli.conf"), conf.to_string()).unwrap();
    }

    /// Runs the launcher in an environment that has only this machine.
    fn run(&self, args: &[&str], stdin: &str, envs: &[(&str, &str)]) -> CommandOutput {
        let path = std::env::var("PATH").unwrap();
        let mut child = Command::new("sh")
            .arg(self.root().join("scripts/ov-agy"))
            .args(args)
            .env_clear()
            .env("HOME", self.path(""))
            .env("PATH", format!("{}:{path}", self.path("tools").display()))
            .env(
                "OPENVIKING_AGY_RELEASES_URL",
                format!("{}/releases", self.github.url),
            )
            // Nothing leaves this machine, whatever goes wrong.
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("OPENVIKING_IDLE_SWEEP", "0")
            .envs(envs.iter().copied())
            .current_dir(self.path("workspace"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that does not read it can be gone already.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        let output = child.wait_with_output().unwrap();
        CommandOutput {
            exit_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    /// `ov-agy update` in a terminal: the exit code, what it printed, and its messages.
    fn update(&self, args: &[&str], envs: &[(&str, &str)]) -> (i32, String, String) {
        let out = self.run(&[&["update"], args].concat(), "", envs);
        (out.exit_code, out.stdout, out.stderr)
    }

    /// Starts a conversation in the CLI and returns the lines that only the user sees.
    fn conversation(&self, more: &Value, envs: &[(&str, &str)]) -> Vec<String> {
        let mut input = json!({"conversationId": "c", "cwd": self.path("workspace")});
        for (key, value) in more.as_object().unwrap() {
            input[key] = value.clone();
        }
        let (root, data) = (self.root(), self.data("antigravity-cli"));
        let mut envs = envs.to_vec();
        envs.push(("PLUGIN_ROOT", root.to_str().unwrap()));
        envs.push(("PLUGIN_DATA", data.to_str().unwrap()));
        let out = self.run(&["hook", "session-start"], &input.to_string(), &envs);
        assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
        let reply: Value = serde_json::from_str(&out.stdout).unwrap();
        let steps = reply["injectSteps"].as_array().cloned().unwrap_or_default();
        let for_user = steps.iter().map(|step| &step["systemMessage"]);
        for_user
            .filter_map(|step| step["metadata"]["user_markdown"].as_str())
            .map(str::to_string)
            .collect()
    }

    fn state(&self) -> Value {
        fs::read(self.path(".openviking/agy-plugin/update.json"))
            .map_or(Value::Null, |bytes| serde_json::from_slice(&bytes).unwrap())
    }

    fn change_state(&self, change: impl FnOnce(&mut Value)) {
        let mut state = match self.state() {
            Value::Null => json!({}),
            state => state,
        };
        change(&mut state);
        let dir = self.path(".openviking/agy-plugin");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("update.json"), state.to_string()).unwrap();
    }

    /// Lets this much time pass for what is stored under these names.
    fn pass(&self, ms: u64, names: &[&str]) {
        self.change_state(|state| {
            for name in names {
                state[*name] = json!(state[*name].as_u64().unwrap() - ms);
            }
        });
    }

    /// Waits for the state that a check in the background leaves.
    fn wait_for(&self, is_done: impl Fn(&Value) -> bool) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let state = self.state();
            if is_done(&state) {
                return state;
            }
            assert!(std::time::Instant::now() < deadline, "{state}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Starts a conversation that begins a check. GitHub answers after that, because a
    /// conversation that starts slowly could already tell what its own check found. Every test
    /// waits for the end of what it began.
    fn begin_check(&self) {
        // So that an error is one of this check.
        self.change_state(|state| state["error"] = Value::Null);
        let before = self.state()["tried_at_ms"].clone();
        self.github.is_slow.store(true, Ordering::SeqCst);
        self.conversation(&json!({}), &[]);
        self.github.is_slow.store(false, Ordering::SeqCst);
        assert_ne!(self.state()["tried_at_ms"], before, "no check was started");
    }

    /// Starts a conversation that begins a check, and returns what the check leaves.
    fn check(&self) -> Value {
        self.begin_check();
        self.wait_for(|state| {
            let time = |name: &str| state[name].as_u64();
            !state["error"].is_null() || time("checked_at_ms") >= time("tried_at_ms")
        })
    }

    /// The same with `updates: auto`, for a check that finds something to install.
    fn install(&self) -> Value {
        self.begin_check();
        self.wait_for(|state| !state["replaced"].is_null() || !state["failed"].is_null())
    }

    /// Starts a conversation that begins no check, and returns what the user is told.
    fn quiet_conversation(&self, more: &Value, envs: &[(&str, &str)]) -> Vec<String> {
        let before = self.state()["tried_at_ms"].clone();
        let told = self.conversation(more, envs);
        assert_eq!(self.state()["tried_at_ms"], before, "a check was started");
        told
    }

    fn installed_version(&self) -> String {
        let manifest = self.root().join(".antigravity-plugin/plugin.json");
        let manifest: Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
        manifest["version"].as_str().unwrap().to_string()
    }

    /// What agy was called with, and what it saw of the environment.
    fn agy_calls(&self) -> String {
        fs::read_to_string(self.path("agy.log")).unwrap_or_default()
    }
}

fn available(version: &str) -> String {
    format!(
        "Version {version} of the OpenViking plugin is available; you have {CURRENT}. To update, \
         run {UPDATE}. What is new: {REPOSITORY}/releases/tag/v{version}"
    )
}

fn install_failed(version: &str, why: &str) -> String {
    format!(
        "Version {version} of the OpenViking plugin is available, but installing it failed: \
         {why}. To try again, run {UPDATE}."
    )
}

/// One call, as from a terminal in the home directory: nothing there says who started it.
fn agy_call(version: &str) -> String {
    format!("plugin install {REPOSITORY}/tree/v{version}\nAGY_CLI_DISABLE_AUTO_UPDATE=1\n")
}

// ── The check and the notice ──────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_version_is_looked_for_and_told_once_a_day() {
    let machine = Machine::new().await;
    let quiet = || machine.quiet_conversation(&json!({}), &[]);
    let nothing: [&str; 0] = [];

    // The first conversation looks, and finds that this is the newest version.
    let state = machine.check();
    assert_eq!(state["latest"], CURRENT);
    let page = format!("HEAD tag/v{CURRENT}");
    assert_eq!(machine.github.asked(), ["HEAD latest", &page]);
    assert_eq!(quiet(), nothing);

    let next = next();
    machine.github.publish(&next, &answers(&next));
    machine.pass(DAY_MS - 60_000, &["tried_at_ms", "checked_at_ms"]);
    assert_eq!(quiet(), nothing, "the answer is not a day old yet");
    machine.pass(60_000, &["tried_at_ms", "checked_at_ms"]);
    let state = machine.check();
    assert_eq!(
        (&state["latest"], &state["unusable"]),
        (&json!(next), &Value::Null)
    );
    let (page, list) = (
        format!("HEAD tag/v{next}"),
        format!("GET download/v{next}/checksums.txt"),
    );
    assert_eq!(machine.github.asked(), ["HEAD latest", &page, &list]);

    // The next one tells the user, and then nobody says it again for a day.
    assert_eq!(quiet(), [available(&next)]);
    assert_eq!(quiet(), nothing);
    machine.pass(DAY_MS - 60_000, &["told_at_ms"]);
    assert_eq!(quiet(), nothing);
    machine.pass(60_000, &["told_at_ms"]);
    assert_eq!(quiet(), [available(&next)]);
    assert_eq!(machine.github.asked(), nothing);
    assert_eq!(machine.agy_calls(), "", "nobody asked for an installation");

    // GitHub learns the version, and nothing of the user's OpenViking.
    let program = format!("ov-agy/{CURRENT}");
    for headers in machine.github.headers.lock().unwrap().iter() {
        assert_eq!(headers["user-agent"], program.as_str());
        let mut names = headers.keys().map(axum::http::HeaderName::as_str);
        let is_known = |name: &str| ["accept", "host", "user-agent"].contains(&name);
        assert!(names.all(is_known), "{headers:?}");
    }
}

/// GitHub does not know a release, a release is only being made, or nobody answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_without_an_answer_is_repeated_after_an_hour() {
    let machine = Machine::new().await;
    let quiet = || machine.quiet_conversation(&json!({}), &[]);
    let nothing: [&str; 0] = [];
    let error = |state: &Value| state["error"].as_str().unwrap_or("none").to_string();

    *machine.github.newest.lock().unwrap() = None;
    let none = "GitHub names no newest release (404 Not Found)";
    assert_eq!(error(&machine.check()), none);
    assert_eq!(quiet(), nothing);
    machine.pass(HOUR_MS - 60_000, &["tried_at_ms"]);
    assert_eq!(quiet(), nothing);

    let next = next();
    *machine.github.newest.lock().unwrap() = Some(next.clone());
    machine.pass(60_000, &["tried_at_ms"]);
    let state = machine.check();
    let unread =
        format!("cannot read checksums.txt of version {next}: the server answers 404 Not Found");
    assert_eq!((error(&state), &state["latest"]), (unread, &Value::Null));
    assert_eq!(quiet(), nothing);

    machine.github.publish(&next, &answers(&next));
    machine.pass(HOUR_MS, &["tried_at_ms"]);
    assert_eq!(error(&machine.check()), "none");
    assert_eq!(quiet(), [available(&next)]);

    let closed = ("OPENVIKING_AGY_RELEASES_URL", "http://127.0.0.1:9/releases");
    let (exit_code, _, said) = machine.update(&["--check"], &[closed]);
    let start = "ov-agy update: cannot look for a new version: GitHub cannot be reached: ";
    assert_eq!(exit_code, 1);
    assert!(
        said.starts_with(start) && said.contains("refused"),
        "{said}"
    );
    // It could hold a password.
    assert!(!said.contains("127.0.0.1"), "{said}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nobody_looks_for_what_a_release_must_not_replace() {
    let machine = Machine::new().await;
    let next = next();
    machine.github.publish(&next, &answers(&next));
    let nothing: [&str; 0] = [];
    // As if an earlier check had found it, so that only the installation can be the reason.
    machine.change_state(|state| *state = json!({"latest": next}));
    let quiet = |more: Value, envs: &[(&str, &str)]| {
        assert_eq!(machine.quiet_conversation(&more, envs), nothing);
    };
    let none = json!({});
    let mode = ("OPENVIKING_UPDATES", "off");
    quiet(none.clone(), &[mode]);
    quiet(none.clone(), &[("OPENVIKING_BYPASS_SESSION", "1")]);
    quiet(none.clone(), &[("OPENVIKING_MEMORY_ENABLED", "0")]);
    quiet(json!({"rootConversationId": "parent"}), &[]);

    let standing = |envs: &[(&str, &str)]| {
        let out = machine.run(&["status", "--offline", "--json"], "", envs);
        let status: Value = serde_json::from_str(&out.stdout).unwrap();
        status["updates"].clone()
    };
    assert_eq!(
        standing(&[mode]),
        json!({"mode": "off", "standing": "off", "latest": null, "checked_at_ms": null,
            "summary": "nobody looks for new versions"})
    );

    // A checkout to which the plugin's folder is a link.
    let (root, checkout) = (machine.root(), machine.path("checkout"));
    fs::rename(&root, &checkout).unwrap();
    symlink(&checkout, &root).unwrap();
    quiet(none.clone(), &[]);
    let not_checked = |why: &str| {
        json!({"mode": "notify", "standing": "not_checked", "latest": null,
            "checked_at_ms": null, "summary": format!("not checked, because {why}")})
    };
    let link = "agy did not make its folder ~/.gemini/config/plugins/openviking";
    assert_eq!(standing(&[]), not_checked(link));
    fs::remove_file(&root).unwrap();
    fs::rename(&checkout, &root).unwrap();

    // A build of one's own, which the launcher prefers.
    let built = root.join("target/release/ov-agy");
    fs::create_dir_all(built.parent().unwrap()).unwrap();
    symlink(ov_agy_bin(), &built).unwrap();
    quiet(none.clone(), &[]);
    assert_eq!(standing(&[]), not_checked("it was built from source"));
    let (exit_code, printed, said) = machine.update(&[], &[]);
    assert_eq!((exit_code, printed.as_str()), (1, ""));
    let expected = format!(
        "ov-agy update: version {next} is available, but it cannot replace this installation, \
         because it was built from source. Update it the way you installed it.\n"
    );
    assert_eq!(said, expected);
    fs::remove_dir_all(root.join("target")).unwrap();
    assert_eq!(machine.agy_calls(), "");

    // The same installation without any of that.
    assert_eq!(standing(&[])["standing"], "available");
    machine.change_state(|state| state["tried_at_ms"] = json!(1));
    assert_eq!(machine.check()["latest"], next);
}

/// The next version is there, but not for this system, or not at the address of the user's mirror.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_that_this_installation_cannot_have() {
    let machine = Machine::new().await;
    let next = next();
    machine.github.publish(&next, &answers(&next));
    let list = format!("0123  ov-agy-v{next}-sparc-sun-solaris.tar.gz\n");
    machine.github.put(&next, "checksums.txt", list.as_bytes());
    machine
        .github
        .put(CURRENT, "checksums.txt", list.as_bytes());
    let why = format!("the release has no {}", archive(&next));
    let state = machine.check();
    assert_eq!(
        (&state["latest"], &state["unusable"]),
        (&json!(next), &json!(why))
    );
    let nothing: [&str; 0] = [];
    assert_eq!(machine.quiet_conversation(&json!({}), &[]), nothing);

    let (exit_code, printed, said) = machine.update(&[], &[]);
    let expected = format!("ov-agy update: version {next} is available, but {why}.\n");
    assert_eq!((exit_code, printed.as_str(), said), (1, "", expected));
    let expected = format!(
        "Version {next} is available; this is {CURRENT}. What is new: \
         {REPOSITORY}/releases/tag/v{next}\nBut {why}.\n"
    );
    assert_eq!(
        machine.update(&["--check"], &[]),
        (0, expected, String::new())
    );

    let status = machine.run(&["status", "--offline"], "", &[]).stdout;
    let line =
        format!("  updates   notify · {next} is available, but not for this installation: {why}\n");
    assert!(status.ends_with(&line), "{status}");

    // The address of a mirror for one version has the files of that version only.
    let mirror = format!("{}/releases/download/v{CURRENT}/", machine.github.url);
    let mirror = [("OPENVIKING_RELEASE_BASE_URL", mirror.as_str())];
    let (exit_code, _, said) = machine.update(&[], &mirror);
    let expected = format!(
        "ov-agy update: version {next} is available, but the address in \
         OPENVIKING_RELEASE_BASE_URL has no {}. With {{version}} in the place of the version, it \
         fits every release.\n",
        archive(&next)
    );
    assert_eq!((exit_code, said), (1, expected));
    assert_eq!(machine.installed_version(), CURRENT);
}

// ── The installation ──────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_installs_the_newest_release() {
    let machine = Machine::new().await;
    // It says what happens by itself, and nothing about this command.
    machine.set(&json!({"updates": "off"}));
    let newest = format!("{CURRENT} is the newest version.\n");
    assert_eq!(machine.update(&[], &[]), (0, newest, String::new()));

    let next = next();
    machine.github.publish(&next, &answers(&next));
    let news = format!("What is new: {REPOSITORY}/releases/tag/v{next}");
    let expected = format!(
        "Version {next} is available; this is {CURRENT}. {news}\n\
         To install it: ~/.gemini/config/plugins/openviking/scripts/ov-agy update\n"
    );
    assert_eq!(
        machine.update(&["--check"], &[]),
        (0, expected, String::new())
    );
    assert_eq!(
        (
            machine.installed_version().as_str(),
            machine.agy_calls().as_str()
        ),
        (CURRENT, "")
    );

    // What an update long ago left behind.
    write_program(&machine.program("antigravity", "0.0.1"), "exit 1");
    machine.github.asked();
    // As in the shell of a model, in a hook of Git.
    let envs = [
        ("ANTIGRAVITY_CONVERSATION_ID", "c"),
        ("GIT_DIR", "/nowhere"),
    ];
    let (exit_code, printed, said) = machine.update(&[], &envs);
    let steps = format!(
        "ov-agy update: downloading version {next}\nov-agy update: installing version {next}\n"
    );
    assert_eq!(said, steps);
    let expected =
        format!("Updated from {CURRENT} to {next}. Open a new conversation to use it. {news}\n");
    assert_eq!((exit_code, printed), (0, expected));
    assert_eq!(machine.agy_calls(), agy_call(&next));
    assert_eq!(machine.installed_version(), next);
    let kept = [CURRENT, &next].map(|version| format!("ov-agy-v{version}"));
    for product in ["antigravity-cli", "antigravity"] {
        assert_eq!(machine.programs(product), kept, "{product}");
    }
    let state = machine.state();
    assert_eq!(
        (&state["failed"], &state["replaced"]),
        (&Value::Null, &Value::Null)
    );

    // The launcher starts it, and the other product has not downloaded it again.
    let version = machine.run(&["--version"], "", &[]);
    assert_eq!(version.stdout, format!("ov-agy {next}\n"));
    let files = |name: &str| format!("GET download/v{next}/{name}");
    let expected = [
        "HEAD latest".to_string(),
        format!("HEAD tag/v{next}"),
        files("checksums.txt"),
        files(&archive(&next)),
        files("checksums.txt"),
    ];
    assert_eq!(machine.github.asked(), expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_installs_a_newer_version_in_the_background() {
    let machine = Machine::new().await;
    machine.set(&json!({"updates": "auto"}));
    let nothing: [&str; 0] = [];
    let next = next();
    machine.github.publish(&next, &answers(&next));
    let state = machine.install();
    assert_eq!(
        (&state["replaced"], &state["failed"]),
        (&json!(CURRENT), &Value::Null)
    );
    assert_eq!(machine.agy_calls(), agy_call(&next));
    assert_eq!(machine.installed_version(), next);
    let version = machine.run(&["--version"], "", &[]);
    assert_eq!(version.stdout, format!("ov-agy {next}\n"));
    // A program that still runs leaves the new folder alone.
    let former = Command::new(machine.program("antigravity-cli", CURRENT))
        .args(["status", "--offline", "--json"])
        .env_clear()
        .env("HOME", machine.path(""))
        .env("PLUGIN_ROOT", machine.root())
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&former.stdout).unwrap();
    let why = format!(
        "not checked, because its folder has version {next}, and this program is {CURRENT}"
    );
    assert_eq!(status["updates"]["summary"], why);

    // The version that was installed says so, once. This one stands for it.
    let machine = Machine::new().await;
    machine.set(&json!({"updates": "auto"}));
    let now = now_ms();
    machine.change_state(|state| {
        *state = json!({"replaced": "0.0.1", "tried_at_ms": now, "checked_at_ms": now});
    });
    let told = machine.quiet_conversation(&json!({}), &[]);
    let expected = format!(
        "The OpenViking plugin was updated from 0.0.1 to {CURRENT}. What is new: \
         {REPOSITORY}/releases/tag/v{CURRENT}"
    );
    assert_eq!(told, [expected]);
    assert_eq!(machine.quiet_conversation(&json!({}), &[]), nothing);

    // It can need more than an installation, so the user decides.
    let major = later(0);
    machine.github.publish(&major, &answers(&major));
    machine.change_state(|state| *state = json!({}));
    machine.check();
    assert_eq!(
        machine.quiet_conversation(&json!({}), &[]),
        [available(&major)]
    );
    assert_eq!(machine.agy_calls(), "");
}

/// agy replaces the whole folder, so nothing may be in it that only the user has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_does_not_delete_what_the_user_has_in_the_folder() {
    type Prepare = fn(&Machine);
    let next = next();
    let own = "its folder holds changes of your own, which agy would delete";
    let cases: [(Prepare, String, bool); 3] = [
        (
            |machine| {
                let root = machine.root();
                let script = root.join("scripts/fetch-binary.sh");
                fs::write(&script, fs::read_to_string(&script).unwrap() + "# mine\n").unwrap();
                fs::write(root.join("mine.md"), "").unwrap();
            },
            format!("{own}: scripts/fetch-binary.sh, mine.md"),
            false,
        ),
        (
            |machine| {
                let commit = ["commit", "-q", "--allow-empty", "-m", "mine"];
                machine.git(&machine.root(), &commit);
            },
            format!("{own}: commits"),
            false,
        ),
        (
            |machine| {
                // Git would find this one instead.
                machine.git(&machine.path(""), &["init", "-q"]);
                fs::remove_dir_all(machine.root().join(".git")).unwrap();
            },
            "its folder has no Git data that would show your changes".to_string(),
            true,
        ),
    ];
    for (prepare, why, is_installed_by_hand) in cases {
        let machine = Machine::new().await;
        machine.set(&json!({"updates": "auto"}));
        machine.github.publish(&next, &answers(&next));
        prepare(&machine);
        let state = machine.install();
        assert_eq!(state["failed"]["why"], why);
        let told = machine.quiet_conversation(&json!({}), &[]);
        assert_eq!(told, [install_failed(&next, &why)]);
        assert_eq!(
            (machine.agy_calls().as_str(), &state["replaced"]),
            ("", &Value::Null)
        );

        let (exit_code, _, said) = machine.update(&[], &[]);
        if is_installed_by_hand {
            assert_eq!(
                (exit_code, machine.installed_version()),
                (0, next.clone()),
                "{said}"
            );
            continue;
        }
        let expected = format!(
            "ov-agy update: version {next} was not installed: {why}\n\
             To do it by hand: agy plugin install {REPOSITORY}/tree/v{next}\n"
        );
        assert_eq!((exit_code, said), (1, expected));
        assert_eq!(
            (
                machine.agy_calls().as_str(),
                machine.installed_version().as_str()
            ),
            ("", CURRENT)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_that_fails_leaves_the_installation_as_it_was() {
    type Prepare = fn(&Machine, &str);
    let machine = Machine::new().await;
    let next = next();
    let cases: [(Prepare, &str); 5] = [
        (
            |machine, next| {
                let list = format!("{}  {}\n", "0".repeat(64), archive(next));
                machine.github.put(next, "checksums.txt", list.as_bytes());
            },
            "the download failed: [ov-agy] SHA256 mismatch for ov-agy-v",
        ),
        (
            |machine, next| {
                let name = format!("v{next}/{}", archive(next));
                machine.github.files.lock().unwrap().remove(&name);
            },
            "the download failed: curl: (22) ",
        ),
        (
            |machine, next| machine.github.publish(next, "echo ov-agy 0.0.1"),
            "the downloaded program does not run here",
        ),
        (
            |machine, _| fs::write(machine.path("agy-fails"), "").unwrap(),
            "agy did not install it: fatal: no space left",
        ),
        (
            |machine, _| {
                fs::remove_file(machine.path("agy-fails")).unwrap();
                fs::write(machine.path("agy-idles"), "").unwrap();
            },
            "agy reported no error, but the plugin's folder has version ",
        ),
    ];
    for (prepare, why) in cases {
        machine.github.publish(&next, &answers(&next));
        prepare(&machine, &next);
        let (exit_code, printed, said) = machine.update(&[], &[]);
        assert_eq!((exit_code, printed.as_str()), (1, ""), "{why}");
        let expected = format!("ov-agy update: version {next} was not installed: {why}");
        assert!(said.contains(&expected), "{said}");
        let by_hand = format!("To do it by hand: agy plugin install {REPOSITORY}/tree/v{next}\n");
        assert!(said.ends_with(&by_hand), "{said}");
        let failed = machine.state()["failed"].clone();
        assert_eq!(failed["version"], next);
        assert!(failed["why"].as_str().unwrap().starts_with(why), "{failed}");
        assert_eq!(machine.installed_version(), CURRENT);
        let version = machine.run(&["--version"], "", &[]).stdout;
        assert_eq!(version, format!("ov-agy {CURRENT}\n"));
        // The launcher would start whatever is there, so only a program that runs may stay.
        let mut kept = vec![format!("ov-agy-v{CURRENT}")];
        if why.starts_with("agy ") {
            kept.push(format!("ov-agy-v{next}"));
        }
        assert_eq!(machine.programs("antigravity-cli"), kept, "{why}");
    }
    // The program did not come from the last attempt, and nothing else of them is left.
    let left: Vec<_> = fs::read_dir(machine.path(".openviking/agy-plugin"))
        .unwrap()
        .collect();
    assert_eq!(left.len(), 2, "update.json and the locks: {left:?}");

    fs::remove_file(machine.path("agy-idles")).unwrap();
    let (exit_code, _, said) = machine.update(&[], &[]);
    assert_eq!(exit_code, 0, "{said}");
    assert!(!said.contains("downloading"), "it is there already: {said}");
    assert_eq!(
        (machine.installed_version(), &machine.state()["failed"]),
        (next, &Value::Null)
    );
}

/// A mirror with the version in its address serves every update.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_from_a_mirror() {
    let machine = Machine::new().await;
    let next = next();
    machine.github.publish(&next, &answers(&next));
    // The mirror has the files, and GitHub only names the version.
    let files = std::mem::take(&mut *machine.github.files.lock().unwrap());
    let mirrored = files
        .into_iter()
        .map(|(path, bytes)| (format!("mirror/{next}/{path}"), bytes));
    machine.github.files.lock().unwrap().extend(mirrored);
    let mirror = format!(
        "{}/releases/download/mirror/{{version}}/v{{version}}/",
        machine.github.url
    );
    let mirror = [("OPENVIKING_RELEASE_BASE_URL", mirror.as_str())];
    let (exit_code, _, said) = machine.update(&[], &mirror);
    assert_eq!(
        (exit_code, machine.installed_version()),
        (0, next.clone()),
        "{said}"
    );

    // Later the launcher downloads from there as well.
    for product in ["antigravity-cli", "antigravity"] {
        fs::remove_dir_all(machine.data(product)).unwrap();
    }
    let version = machine.run(&["--version"], "", &mirror);
    assert_eq!(
        version.stdout,
        format!("ov-agy {next}\n"),
        "{}",
        version.stderr
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_updates_do_not_run_at_the_same_time() {
    let machine = Machine::new().await;
    machine.set(&json!({"updates": "auto"}));
    let next = next();
    machine.github.publish(&next, &answers(&next));
    let locks = machine.path(".openviking/agy-plugin/locks");
    fs::create_dir_all(&locks).unwrap();
    let lock = fs::File::create(locks.join("update.lock")).unwrap();
    FileExt::lock_exclusive(&lock).unwrap();

    let (exit_code, printed, said) = machine.update(&[], &[]);
    let expected = "ov-agy update: another update is running; try again in a minute\n";
    assert_eq!(
        (exit_code, printed.as_str(), said.as_str()),
        (1, "", expected)
    );
    assert_eq!(machine.update(&["--check"], &[]).0, 0);
    // What a conversation starts gives up as well.
    let out = machine.run(&["update", "--background"], "", &[]);
    assert_eq!(
        (out.exit_code, out.stdout.as_str(), out.stderr.as_str()),
        (0, "", "")
    );
    let state = machine.state();
    assert_eq!(
        (&state["failed"], &state["replaced"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(
        (
            machine.agy_calls().as_str(),
            machine.installed_version().as_str()
        ),
        ("", CURRENT)
    );

    FileExt::unlock(&lock).unwrap();
    let out = machine.run(&["update", "--background"], "", &[]);
    assert_eq!((out.exit_code, out.stdout.as_str()), (0, ""));
    assert_eq!(machine.installed_version(), next);
}

// ── Where it is shown ─────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_doctor_and_the_status_line_show_where_it_stands() {
    let machine = Machine::new().await;
    let next = next();
    let hour_ago = now_ms() - HOUR_MS;
    let answered = json!({"tried_at_ms": hour_ago, "checked_at_ms": hour_ago, "latest": next});
    let failed = json!({"version": next, "at_ms": hour_ago, "why": "no space left"});
    let command = "~/.gemini/config/plugins/openviking/scripts/ov-agy update";
    let mut error = json!({"tried_at_ms": hour_ago, "error": "no route"});
    error["latest"] = json!(CURRENT);
    let with = |key: &str, value: &Value| {
        let mut state = answered.clone();
        state[key] = value.clone();
        state
    };
    let waits = format!(" · \u{1b}[33mupdate {next}\u{1b}[0m");
    // What is known, and how the three show it.
    let cases = [
        (
            json!({}),
            "notify",
            "unknown",
            "not checked yet".to_string(),
            "",
            "info",
        ),
        (
            with("latest", &json!(CURRENT)),
            "notify",
            "newest",
            format!("{CURRENT} is the newest version, checked 1h ago"),
            "",
            "ok",
        ),
        (
            error,
            "notify",
            "check_failed",
            "the last check failed 1h ago: no route".to_string(),
            "",
            "info",
        ),
        (
            answered.clone(),
            "notify",
            "available",
            format!("{next} is available: run {command}"),
            waits.as_str(),
            "info",
        ),
        // It will be there before the user could do anything.
        (
            answered.clone(),
            "auto",
            "available",
            format!("{next} is available: run {command}"),
            "",
            "info",
        ),
        (
            with("failed", &failed),
            "auto",
            "failed",
            format!("{next} is available, but installing it failed 1h ago: no space left"),
            waits.as_str(),
            "warn",
        ),
    ];
    for (state, mode, standing, summary, in_line, level) in cases {
        machine.change_state(|known| *known = state.clone());
        let envs = [("OPENVIKING_UPDATES", mode)];
        let status = machine.run(&["status", "--offline", "--json"], "", &envs);
        let status: Value = serde_json::from_str(&status.stdout).unwrap();
        let checked_at_ms = state.get("checked_at_ms");
        let expected = json!({"mode": mode, "standing": standing, "summary": summary,
            "latest": state.get("latest"), "checked_at_ms": checked_at_ms});
        assert_eq!(status["updates"], expected);
        let text = machine.run(&["status", "--offline"], "", &envs).stdout;
        assert!(
            text.ends_with(&format!("\n  updates   {mode} · {summary}\n")),
            "{text}"
        );

        let report = machine.run(&["doctor", "--offline", "--json"], "", &envs);
        let report: Value = serde_json::from_str(&report.stdout).unwrap();
        assert_eq!(report["updates"], expected);
        let findings = report["sections"][0]["findings"].as_array().unwrap();
        let title = format!("updates ({mode}): {summary}");
        let levels: Vec<&Value> = findings
            .iter()
            .filter(|finding| finding["title"] == title)
            .map(|finding| &finding["level"])
            .collect();
        assert_eq!(levels, [level], "{findings:?}");

        let line = machine.run(&["statusline"], "{}", &envs).stdout;
        assert_eq!(line, format!("OpenViking{in_line}\n"));
    }
    let nothing: [&str; 0] = [];
    assert_eq!(machine.github.asked(), nothing, "they only read");
}
