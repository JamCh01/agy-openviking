//! Updates of the plugin itself. agy installs it from GitHub and never looks for a newer version.
//! So a new conversation starts a check in the background, and `ov-agy update` installs what it
//! finds: the program first, then the plugin's folder, which `agy plugin install` replaces. Only
//! an installation that runs the program of a release is checked and replaced. What was built from
//! source belongs to whoever built it.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::cli::UpdateArgs;
use crate::client;
use crate::config::{self, AdvisoryLock, PrivateOpenMode, ResolvedConfig, UpdateMode};
use crate::data_dirs;
use crate::doctor::{self, describe_age};
use crate::hooks::stop::detach_from_hook_process_group;
use crate::output::{self, line, say};
use crate::wire::{InjectOutput, UpdateReport};

const NAME: &str = "update";

/// The version of this program.
const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// The launcher of an installation that can be updated: agy has one folder for the plugin.
const LAUNCHER: &str = "~/.gemini/config/plugins/openviking/scripts/ov-agy";

/// How long an answer about the newest release counts, and how often the user is told about it.
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// The wait after a check that failed or did not finish.
const HOUR_MS: u64 = 60 * 60 * 1000;

const REQUEST_LIMIT: Duration = Duration::from_secs(10);
/// `scripts/fetch-binary.sh` gives its two downloads 60 and 30 seconds.
const DOWNLOAD_LIMIT: Duration = Duration::from_mins(2);
const INSTALL_LIMIT: Duration = Duration::from_mins(3);
const GIT_LIMIT: Duration = Duration::from_secs(20);
/// macOS scans a new program before it runs for the first time, which takes seconds.
const FIRST_RUN_LIMIT: Duration = Duration::from_secs(30);

// ── Where the releases are ────────────────────────────────────────────────

fn variable(name: &str) -> Option<String> {
    let value = std::env::var(name).ok()?;
    let value = value.trim().trim_end_matches('/');
    (!value.is_empty()).then(|| value.to_string())
}

/// The repository, by the variable that `scripts/fetch-binary.sh` reads as well.
fn repository() -> String {
    let name = variable("OPENVIKING_AGY_RELEASE_REPO");
    let name = name.unwrap_or_else(|| "JamCh01/agy-openviking".to_string());
    format!("https://github.com/{name}")
}

fn releases() -> String {
    variable("OPENVIKING_AGY_RELEASES_URL").unwrap_or_else(|| format!("{}/releases", repository()))
}

/// The page with the notes of a release.
fn notes(version: &str) -> String {
    format!("{}/releases/tag/v{version}", repository())
}

/// What agy installs a release from.
fn source(version: &str) -> String {
    format!("{}/tree/v{version}", repository())
}

fn mirror() -> Option<String> {
    variable("OPENVIKING_RELEASE_BASE_URL").or_else(|| variable("OPENVIKING_AGY_RELEASE_BASE_URL"))
}

/// The address of the files of a release.
fn files(version: &str) -> String {
    mirror().map_or_else(
        || format!("{}/download/v{version}", releases()),
        |mirror| mirror.replace("{version}", version),
    )
}

/// The file of a release with the program for this system.
fn archive(version: &str) -> String {
    let (system, kind) = match std::env::consts::OS {
        "macos" => ("apple-darwin", "tar.gz"),
        "windows" => ("pc-windows-msvc", "zip"),
        _ => ("unknown-linux-musl", "tar.gz"),
    };
    let processor = std::env::consts::ARCH;
    format!("ov-agy-v{version}-{processor}-{system}.{kind}")
}

/// How the launcher names the program of a release.
fn program_name(version: &str) -> String {
    format!("ov-agy-v{version}{}", std::env::consts::EXE_SUFFIX)
}

/// The three numbers of a release, and `None` for anything else, such as a preview.
fn numbers(version: &str) -> Option<[u64; 3]> {
    let number = |part: &str| {
        let is_plain = part.bytes().all(|byte| byte.is_ascii_digit());
        is_plain.then(|| part.parse().ok()).flatten()
    };
    let numbers: Option<Vec<u64>> = version.split('.').map(number).collect();
    numbers?.try_into().ok()
}

// ── What is known ─────────────────────────────────────────────────────────

/// What is known about newer versions. All agy products share the plugin's folder, so they share
/// this as well.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// When the last check began.
    tried_at_ms: u64,
    /// When the last check with an answer ended. It is before `tried_at_ms` while a check runs and
    /// after one that failed.
    checked_at_ms: u64,
    /// Why the last check failed.
    error: Option<String>,
    /// The newest release.
    latest: Option<String>,
    /// Why this installation cannot have it.
    unusable: Option<String>,
    /// The last installation that failed.
    failed: Option<Failure>,
    /// The version that was replaced in the background, until the user is told.
    replaced: Option<String>,
    /// When the user was last told about a newer version.
    told_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Failure {
    version: String,
    at_ms: u64,
    why: String,
}

/// Where an installation stands.
enum Standing {
    Off,
    /// Nobody looks for updates of it, because of this.
    NotChecked(String),
    Unknown,
    CheckFailed(u64, String),
    /// It is the newest, as of this time.
    Newest(u64),
    Available(String),
    /// Something is newer, but this installation cannot have it.
    Unusable(String, String),
    Failed(Failure),
}

/// The directory of a run outside agy, which is the same for every product.
fn shared_dir(cfg: &ResolvedConfig) -> PathBuf {
    cfg.ov_home_dir.join("agy-plugin")
}

impl State {
    fn load(cfg: &ResolvedConfig) -> Self {
        config::read_json_optional(&shared_dir(cfg).join("update.json")).unwrap_or_default()
    }

    /// Changes what is known, under a lock: hooks and a check write at the same time. `None` when
    /// it cannot be stored.
    fn change(cfg: &ResolvedConfig, change: impl FnOnce(&mut Self)) -> Option<Self> {
        let dir = shared_dir(cfg);
        let lock = dir.join("locks").join("update-state.lock");
        let _lock = config::acquire_exclusive_lock(&lock, Duration::from_millis(500)).ok()?;
        let mut state = Self::load(cfg);
        change(&mut state);
        config::write_json_atomic(&dir.join("update.json"), &state).ok()?;
        Some(state)
    }

    /// Makes a change that is due once, however many conversations start at the same time. `None`
    /// when it is not due, when another process was faster, and when it cannot be stored.
    fn claim(
        cfg: &ResolvedConfig,
        is_due: impl Fn(&Self) -> bool,
        change: impl FnOnce(&mut Self),
    ) -> Option<Self> {
        // Mostly nothing is due, and then nothing is locked or written.
        if !is_due(&Self::load(cfg)) {
            return None;
        }
        let mut is_mine = false;
        let state = Self::change(cfg, |state| {
            is_mine = is_due(state);
            if is_mine {
                change(state);
            }
        });
        state.filter(|_| is_mine)
    }

    fn standing(&self) -> Standing {
        let newer = |latest: &&String| numbers(latest) > numbers(CURRENT);
        if let Some(latest) = self.latest.as_ref().filter(newer) {
            let failed = self.failed.as_ref();
            return match (&self.unusable, failed.filter(|f| f.version == *latest)) {
                (Some(why), _) => Standing::Unusable(latest.clone(), why.clone()),
                (None, Some(failure)) => Standing::Failed(failure.clone()),
                (None, None) => Standing::Available(latest.clone()),
            };
        }
        match &self.error {
            Some(error) => Standing::CheckFailed(self.tried_at_ms, error.clone()),
            None if self.checked_at_ms == 0 => Standing::Unknown,
            None => Standing::Newest(self.checked_at_ms),
        }
    }

    /// The newer version that `auto` installs. One with a new major number can need changes by
    /// hand, so the user is only told about it.
    fn automatic(&self, mode: UpdateMode) -> Option<String> {
        let major = |version: &str| numbers(version).map(|[major, ..]| major);
        match self.standing() {
            Standing::Available(version) | Standing::Failed(Failure { version, .. })
                if mode == UpdateMode::Auto && major(&version) == major(CURRENT) =>
            {
                Some(version)
            }
            _ => None,
        }
    }

    fn check_is_due(&self, mode: UpdateMode, now: u64) -> bool {
        let is_answered = self.checked_at_ms >= self.tried_at_ms;
        // `auto` was switched on after the check, or the installation did not finish.
        let is_waiting =
            self.automatic(mode).is_some() && !matches!(self.standing(), Standing::Failed(_));
        let wait = if is_answered && !is_waiting {
            DAY_MS
        } else {
            HOUR_MS
        };
        now.abs_diff(self.tried_at_ms) >= wait
    }

    /// The newer version for which the user has to do something.
    fn waits_for_user(&self, mode: UpdateMode) -> Option<String> {
        match self.standing() {
            Standing::Available(version) if self.automatic(mode).is_none() => Some(version),
            Standing::Failed(failure) => Some(failure.version),
            _ => None,
        }
    }
}

// ── What the user is told ─────────────────────────────────────────────────

/// Where this installation stands, for `status` and `doctor`.
#[must_use]
pub fn report(cfg: &ResolvedConfig) -> UpdateReport {
    let state = State::load(cfg);
    let standing = match Installation::find() {
        _ if cfg.updates == UpdateMode::Off => Standing::Off,
        Err(why) => Standing::NotChecked(why),
        Ok(_) => state.standing(),
    };
    let (label, summary) = match &standing {
        Standing::Off => ("off", "nobody looks for new versions".to_string()),
        Standing::NotChecked(why) => ("not_checked", format!("not checked, because {why}")),
        Standing::Unknown => ("unknown", "not checked yet".to_string()),
        Standing::CheckFailed(at, error) => (
            "check_failed",
            format!("the last check failed {}: {error}", describe_age(*at)),
        ),
        Standing::Newest(at) => (
            "newest",
            format!(
                "{CURRENT} is the newest version, checked {}",
                describe_age(*at)
            ),
        ),
        Standing::Available(version) => (
            "available",
            format!("{version} is available: run {LAUNCHER} update"),
        ),
        Standing::Unusable(version, why) => (
            "unusable",
            format!("{version} is available, but not for this installation: {why}"),
        ),
        Standing::Failed(Failure {
            version,
            at_ms,
            why,
        }) => (
            "failed",
            format!(
                "{version} is available, but installing it failed {}: {why}",
                describe_age(*at_ms)
            ),
        ),
    };
    let is_checked = !matches!(standing, Standing::Off | Standing::NotChecked(_));
    UpdateReport {
        mode: cfg.updates.label().to_string(),
        standing: label.to_string(),
        latest: state.latest.filter(|_| is_checked),
        checked_at_ms: (is_checked && state.checked_at_ms > 0).then_some(state.checked_at_ms),
        summary,
    }
}

/// The newer version that waits for the user, for the status line.
#[must_use]
pub fn waiting(cfg: &ResolvedConfig) -> Option<String> {
    if cfg.updates == UpdateMode::Off {
        return None;
    }
    let version = State::load(cfg).waits_for_user(cfg.updates)?;
    Installation::find().is_ok().then_some(version)
}

/// What a new conversation shows the user about updates, in a step that the model does not get:
/// once that the plugin was updated, and once a day that a newer version waits.
#[must_use]
pub fn notice(cfg: &ResolvedConfig) -> InjectOutput {
    if cfg.updates == UpdateMode::Off || Installation::find().is_err() {
        return InjectOutput::empty();
    }
    // What cannot be stored is not told either, because every conversation would tell it.
    let mut former = None;
    let is_replaced = |state: &State| state.replaced.is_some();
    let told = State::claim(cfg, is_replaced, |state| former = state.replaced.take());
    let former = former.filter(|former| told.is_some() && numbers(former) < numbers(CURRENT));
    if let Some(former) = former {
        return InjectOutput::user_notice(format!(
            "The OpenViking plugin was updated from {former} to {CURRENT}. What is new: {}",
            notes(CURRENT)
        ));
    }
    let now = config::now_epoch_ms();
    let is_due = |state: &State| {
        state.waits_for_user(cfg.updates).is_some() && now.abs_diff(state.told_at_ms) >= DAY_MS
    };
    let told = State::claim(cfg, is_due, |state| state.told_at_ms = now);
    let command = format!("`{LAUNCHER} update` in a terminal");
    InjectOutput::user_notice(match told.map(|state| state.standing()) {
        Some(Standing::Available(version)) => format!(
            "Version {version} of the OpenViking plugin is available; you have {CURRENT}. \
             To update, run {command}. What is new: {}",
            notes(&version)
        ),
        Some(Standing::Failed(Failure { version, why, .. })) => format!(
            "Version {version} of the OpenViking plugin is available, but installing it failed: \
             {why}. To try again, run {command}."
        ),
        _ => return InjectOutput::empty(),
    })
}

// ── The check ─────────────────────────────────────────────────────────────

/// Starts a check in the background when one is due. It runs detached, so that it never delays the
/// conversation that is starting.
pub fn start_check(cfg: &ResolvedConfig) {
    if cfg.updates == UpdateMode::Off || Installation::find().is_err() {
        return;
    }
    let now = config::now_epoch_ms();
    let is_due = |state: &State| state.check_is_due(cfg.updates, now);
    let claimed = State::claim(cfg, is_due, |state| state.tried_at_ms = now);
    let Some(exe) = claimed.and_then(|_| std::env::current_exe().ok()) else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.args([NAME, "--background"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach_from_hook_process_group(&mut cmd);
    let spawned = cmd.spawn().map(|child| child.id());
    cfg.log_debug(
        NAME,
        "check_spawned",
        json!({ "pid": spawned.as_ref().ok(), "error": spawned.err().map(|e| e.to_string()) }),
    );
}

/// Asks for the newest release and stores the answer.
async fn check(cfg: &ResolvedConfig) -> Result<State, String> {
    let tried_at_ms = config::now_epoch_ms();
    let found = newest_release(cfg).await;
    let stored = State::change(cfg, |state| {
        state.tried_at_ms = tried_at_ms;
        state.error = found.as_ref().err().cloned();
        if let Ok((latest, unusable)) = &found {
            state.checked_at_ms = config::now_epoch_ms();
            state.latest = Some(latest.clone());
            state.unusable.clone_from(unusable);
        }
    });
    cfg.log_debug(
        NAME,
        if found.is_ok() {
            "checked"
        } else {
            "check_error"
        },
        json!({ "latest": found.as_ref().ok(), "error": found.as_ref().err() }),
    );
    found?;
    stored.ok_or_else(|| format!("cannot write to {}", shared_dir(cfg).display()))
}

/// The version of the newest release, and why this installation cannot have it, if there is a
/// reason. GitHub redirects the address of the newest release to its page, and unlike its API that
/// has no quota.
async fn newest_release(cfg: &ResolvedConfig) -> Result<(String, Option<String>), String> {
    let releases = releases();
    let http = client::tls_client_builder(cfg, releases.starts_with("https:"))
        .user_agent(concat!("ov-agy/", env!("CARGO_PKG_VERSION")))
        .referer(false)
        .timeout(REQUEST_LIMIT)
        .build()
        .map_err(|error| cause(&error))?;
    let page = http.head(format!("{releases}/latest")).send().await;
    let page = page.map_err(|error| format!("GitHub cannot be reached: {}", cause(&error)))?;
    let tag = page.url().path().rsplit_once("/releases/tag/v");
    let Some((_, version)) = tag.filter(|(_, version)| numbers(version).is_some()) else {
        let status = page.status();
        return Err(format!("GitHub names no newest release ({status})"));
    };
    if numbers(version) <= numbers(CURRENT) {
        return Ok((version.to_string(), None));
    }
    let unusable = (!has_program(&http, version).await?).then(|| {
        let archive = archive(version);
        match mirror() {
            Some(mirror) if !mirror.contains("{version}") => format!(
                "the address in OPENVIKING_RELEASE_BASE_URL has no {archive}. With {{version}} in \
                 the place of the version, it fits every release"
            ),
            Some(_) => format!("the address in OPENVIKING_RELEASE_BASE_URL has no {archive}"),
            None => format!("the release has no {archive}"),
        }
    });
    Ok((version.to_string(), unusable))
}

/// Whether the release has the program for this system. The error is for a list that cannot be
/// read, as in the minutes in which a release is being made.
async fn has_program(http: &Client, version: &str) -> Result<bool, String> {
    let failed = |why: String| format!("cannot read checksums.txt of version {version}: {why}");
    let list = http.get(format!("{}/checksums.txt", files(version)));
    let list = list.send().await.map_err(|error| failed(cause(&error)))?;
    if !list.status().is_success() {
        return Err(failed(format!("the server answers {}", list.status())));
    }
    let list = list.text().await.map_err(|error| failed(cause(&error)))?;
    let archive = archive(version);
    Ok(list.lines().any(|line| {
        let name = line.split_whitespace().nth(1).unwrap_or_default();
        name.trim_start_matches('*') == archive
    }))
}

/// The innermost reason, without the address, which can hold a password.
fn cause(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return format!("no answer within {} s", REQUEST_LIMIT.as_secs());
    }
    let mut cause: &dyn std::error::Error = error;
    while let Some(inner) = cause.source() {
        cause = inner;
    }
    cause.to_string()
}

// ── The installation ──────────────────────────────────────────────────────

/// An installation that a release can replace.
struct Installation {
    /// The plugin's folder.
    root: PathBuf,
    /// The directory of this program, where the launcher puts what it downloads.
    bin: PathBuf,
}

impl Installation {
    /// The installation that this program belongs to, or why a release cannot replace it.
    fn find() -> Result<Self, String> {
        let program = std::env::current_exe().map_err(|error| error.to_string())?;
        if program.file_name() != Some(OsStr::new(&program_name(CURRENT))) {
            return Err("it was built from source".to_string());
        }
        let root = doctor::plugin_root().ok_or("agy has no folder for the plugin")?;
        let plugins = dirs::home_dir().map(|home| home.join(".gemini/config/plugins"));
        let agys = plugins.and_then(|plugins| fs::canonicalize(plugins).ok());
        // It is a link to a checkout, or belongs to a single workspace.
        if fs::canonicalize(&root).ok() != agys.map(|plugins| plugins.join("openviking")) {
            let root = output::short_path(&root);
            return Err(format!("agy did not make its folder {root}"));
        }
        match doctor::manifest_version(&root) {
            Some(version) if version == CURRENT => Ok(Self {
                bin: program.parent().unwrap_or(&root).to_path_buf(),
                root,
            }),
            version => Err(format!(
                "its folder has version {}, and this program is {CURRENT}",
                version.as_deref().unwrap_or("?")
            )),
        }
    }

    /// Installs a release unless something would be lost, and stores how that ended.
    fn update(
        &self,
        cfg: &ResolvedConfig,
        version: &str,
        is_automatic: bool,
    ) -> Result<(), String> {
        let result = match self.own_changes(cfg) {
            Ok(changes) if !changes.is_empty() => Err(format!(
                "its folder holds changes of your own, which agy would delete: {}",
                output::listed(&changes)
            )),
            // Whoever types the command has asked for it.
            Err(unknown) if is_automatic => Err(unknown),
            _ => self.install(cfg, version),
        };
        let why = result.as_ref().err().cloned();
        cfg.log_debug(
            NAME,
            if why.is_none() {
                "installed"
            } else {
                "install_error"
            },
            json!({ "from": CURRENT, "to": version, "error": why }),
        );
        State::change(cfg, |state| {
            if why.is_none() && is_automatic {
                state.replaced.get_or_insert_with(|| CURRENT.to_string());
            }
            state.failed = why.map(|why| Failure {
                version: version.to_string(),
                at_ms: config::now_epoch_ms(),
                why,
            });
        });
        result
    }

    /// Nothing changes before the new program has run here, and agy leaves the folder as it is
    /// when it cannot fetch the new one.
    fn install(&self, cfg: &ResolvedConfig, version: &str) -> Result<(), String> {
        let agy = agy().ok_or("the program agy was not found")?;
        let name = program_name(version);
        let program = self.bin.join(&name);
        if !is_version(cfg, &program, version) {
            say(NAME, &format!("downloading version {version}"));
            let mut fetch = Command::new("sh");
            fetch
                .arg(self.root.join("scripts/fetch-binary.sh"))
                .arg(version)
                .arg(&program)
                .env("OPENVIKING_RELEASE_BASE_URL", files(version));
            run_program(cfg, &mut fetch, DOWNLOAD_LIMIT)
                .map_err(|error| format!("the download failed: {error}"))?;
            if !is_version(cfg, &program, version) {
                let _ = fs::remove_file(&program);
                return Err("the downloaded program does not run here".to_string());
            }
        }
        // The other products start this version without a download of their own.
        let bins = self.bins(cfg);
        for bin in &bins {
            let _ = fs::hard_link(&program, bin.join(&name));
        }

        say(NAME, &format!("installing version {version}"));
        let mut install = Command::new(agy);
        install.args(["plugin", "install", &source(version)]);
        // As in a terminal: these are for programs that agy starts.
        for (name, _) in std::env::vars_os() {
            let text = name.to_string_lossy();
            if text.starts_with("ANTIGRAVITY_") || text.starts_with("PLUGIN_") {
                install.env_remove(&name);
            }
        }
        // agy updates itself when it starts, and nobody has asked for that here.
        install.env("AGY_CLI_DISABLE_AUTO_UPDATE", "1");
        run_program(cfg, without_git(&mut install), INSTALL_LIMIT)
            .map_err(|error| format!("agy did not install it: {error}"))?;
        let installed = doctor::manifest_version(&self.root);
        if installed.as_deref() != Some(version) {
            return Err(format!(
                "agy reported no error, but the plugin's folder has version {}",
                installed.as_deref().unwrap_or("?")
            ));
        }
        // Hooks of this version can still be running, so its program stays until the next time.
        let needed = [name, program_name(CURRENT)];
        for old in bins.iter().flat_map(|bin| programs(bin)) {
            if !needed.iter().any(|name| old.ends_with(name)) {
                let _ = fs::remove_file(old);
            }
        }
        Ok(())
    }

    /// Where the launcher keeps programs: one directory for each agy product.
    fn bins(&self, cfg: &ResolvedConfig) -> Vec<PathBuf> {
        let mut bins = vec![self.bin.clone()];
        let found = data_dirs::find(cfg).into_iter();
        bins.extend(found.map(|dir| dir.path.join("bin")));
        bins.retain(|bin| !programs(bin).is_empty());
        bins
    }

    /// What agy would delete with the folder, because it is not from a release: files that were
    /// changed or added, and commits. The error says why nobody can tell.
    fn own_changes(&self, cfg: &ResolvedConfig) -> Result<Vec<String>, String> {
        // Without it, Git would take a repository further up, such as one of the home directory.
        if !self.root.join(".git").exists() {
            return Err("its folder has no Git data that would show your changes".to_string());
        }
        let git = |args: &[&str]| {
            let mut git = Command::new("git");
            git.arg("--no-optional-locks")
                .arg("-C")
                .arg(&self.root)
                .args(args);
            run_program(cfg, without_git(&mut git), GIT_LIMIT)
                .map_err(|error| format!("its Git data cannot be read: {error}"))
        };
        let status = git(&["status", "--porcelain", "--untracked-files=normal"])?;
        let file = |line: &str| line.get(3..).unwrap_or(line).to_string();
        let mut changes: Vec<String> = status.lines().map(file).collect();
        // A commit that came with the clone belongs to a branch or a tag of GitHub.
        let known = git(&[
            "for-each-ref",
            "--contains=HEAD",
            "refs/remotes",
            "refs/tags",
        ])?;
        if known.is_empty() {
            changes.push("commits".to_string());
        }
        Ok(changes)
    }
}

/// The programs that the launcher has downloaded into the directory.
fn programs(bin: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(bin).into_iter().flatten().flatten();
    let is_program = |path: &PathBuf| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        name.starts_with("ov-agy-v")
    };
    entries
        .map(|entry| entry.path())
        .filter(is_program)
        .collect()
}

/// The program of agy's CLI. A desktop app starts with a short `PATH`, so the usual places follow.
fn agy() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut places: Vec<PathBuf> = std::env::split_paths(&path).collect();
    places.extend(dirs::home_dir().map(|home| home.join(".local/bin")));
    places.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    first_program(&places, &format!("agy{}", std::env::consts::EXE_SUFFIX))
}

/// The first file of that name in these directories. A relative one does not count, because it
/// would run a file of the workspace.
fn first_program(places: &[PathBuf], name: &str) -> Option<PathBuf> {
    let places = places.iter().filter(|place| place.is_absolute());
    places
        .map(|place| place.join(name))
        .find(|program| program.is_file())
}

/// Whether this is the program of that version and runs here.
fn is_version(cfg: &ResolvedConfig, program: &Path, version: &str) -> bool {
    let printed = run_program(cfg, Command::new(program).arg("--version"), FIRST_RUN_LIMIT);
    printed.is_ok_and(|printed| printed == format!("ov-agy {version}"))
}

/// Leaves out what names another repository, as in a hook of Git.
fn without_git(command: &mut Command) -> &mut Command {
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        command.env_remove(name);
    }
    command
}

/// Runs a program to its end and returns what it printed, or the last thing it said when it
/// failed. Only the owner of the update lock may call it: the output goes through two files,
/// because a process that it leaves behind would keep a pipe open.
fn run_program(
    cfg: &ResolvedConfig,
    command: &mut Command,
    limit: Duration,
) -> Result<String, String> {
    let files = ["update.out", "update.err"].map(|name| shared_dir(cfg).join(name));
    let result = run_with_files(command, limit, &files);
    for file in &files {
        let _ = fs::remove_file(file);
    }
    result
}

fn run_with_files(
    command: &mut Command,
    limit: Duration,
    [out, err]: &[PathBuf; 2],
) -> Result<String, String> {
    let name = Path::new(command.get_program()).file_name();
    let name = name.unwrap_or_default().to_string_lossy().into_owned();
    let open = |path| {
        config::open_private_file(path, PrivateOpenMode::TruncateWrite)
            .map_err(|error| format!("cannot write {}: {error}", output::short_path(path)))
    };
    command
        .stdin(Stdio::null())
        .stdout(open(out)?)
        .stderr(open(err)?);
    // Not in the workspace, and not in the folder that is replaced.
    if let Some(home) = dirs::home_dir() {
        command.current_dir(home);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start {name}: {error}"))?;
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{name} did not finish within {} s",
                    limit.as_secs()
                ));
            }
        }
    };
    let printed = |path| {
        let bytes = fs::read(path).unwrap_or_default();
        String::from_utf8_lossy(&bytes).trim_end().to_string()
    };
    if status.success() {
        return Ok(printed(out));
    }
    let said = [printed(err), printed(out)];
    let last = said.iter().find_map(|said| said.lines().last());
    let last = last.map_or_else(|| format!("{name}: {status}"), output::plain);
    Err(client::one_line(&last, 200))
}

// ── The command ───────────────────────────────────────────────────────────

/// Held by whoever installs, so that two do not do it at the same time.
fn lock(cfg: &ResolvedConfig) -> Option<AdvisoryLock> {
    let lock = shared_dir(cfg).join("locks").join("update.lock");
    config::try_acquire_exclusive_lock(&lock).ok().flatten()
}

/// Installs the newest release, or with `--check` only says which one it is. Returns 0 when this
/// is the newest version or was replaced by it, else 1.
pub async fn run(args: UpdateArgs) -> i32 {
    let cfg = ResolvedConfig::load(None);
    if args.background {
        run_in_background(&cfg).await;
        return 0;
    }
    let state = match check(&cfg).await {
        Ok(state) => state,
        Err(why) => return output::failed(NAME, &format!("cannot look for a new version: {why}")),
    };
    let (version, unusable) = match state.standing() {
        Standing::Available(version) | Standing::Failed(Failure { version, .. }) => (version, None),
        Standing::Unusable(version, why) => (version, Some(why)),
        _ => {
            line(&match state.latest {
                Some(latest) if latest != CURRENT => {
                    format!("This is version {CURRENT}, and the newest release is {latest}.")
                }
                _ => format!("{CURRENT} is the newest version."),
            });
            return 0;
        }
    };
    let lock = (!args.check).then(|| lock(&cfg));
    if matches!(lock, Some(None)) {
        return output::failed(NAME, "another update is running; try again in a minute");
    }
    let installation = Installation::find().map_err(|why| {
        format!("it cannot replace this installation, because {why}. Update it the way you installed it")
    });
    let installation = installation.and_then(|found| unusable.map_or(Ok(found), Err));
    if args.check {
        line(&format!(
            "Version {version} is available; this is {CURRENT}. What is new: {}",
            notes(&version)
        ));
        line(&match installation {
            Ok(_) => format!("To install it: {LAUNCHER} update"),
            Err(why) => format!("But {why}."),
        });
        return 0;
    }
    let installation = match installation {
        Ok(installation) => installation,
        Err(why) => {
            let said = format!("version {version} is available, but {why}.");
            return output::failed(NAME, &said);
        }
    };
    if let Err(why) = installation.update(&cfg, &version, false) {
        let by_hand = format!("agy plugin install {}", source(&version));
        return output::failed(
            NAME,
            &format!("version {version} was not installed: {why}\nTo do it by hand: {by_hand}"),
        );
    }
    line(&format!(
        "Updated from {CURRENT} to {version}. Open a new conversation to use it. What is new: {}",
        notes(&version)
    ));
    0
}

/// The check that a new conversation starts, and with `auto` the installation of what it finds.
async fn run_in_background(cfg: &ResolvedConfig) {
    let Ok(state) = check(cfg).await else {
        return;
    };
    let Some(version) = state.automatic(cfg.updates) else {
        return;
    };
    let Some(_lock) = lock(cfg) else {
        return;
    };
    if let Ok(installation) = Installation::find() {
        let _ = installation.update(cfg, &version, true);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn only_a_release_has_three_numbers() {
        assert_eq!(numbers("0.10.2"), Some([0, 10, 2]));
        for other in [
            "",
            "1.2",
            "1.2.3.4",
            "1.2.3-rc1",
            "v1.2.3",
            "1.+2.3",
            "1..3",
            "latest",
        ] {
            assert_eq!(numbers(other), None, "{other}");
        }
        assert!(numbers("0.10.0") > numbers("0.9.9"), "numbers, not text");
        assert!(numbers("1.2.3-rc1") < numbers("0.0.1"), "never newer");
        assert!(numbers(CURRENT).is_some());
    }

    /// The state after a check at `tried_at_ms` that found this version.
    fn found(latest: &str, tried_at_ms: u64) -> State {
        State {
            tried_at_ms,
            checked_at_ms: tried_at_ms + 1,
            latest: Some(latest.to_string()),
            ..State::default()
        }
    }

    #[test]
    fn a_check_is_due_after_a_day_and_after_an_hour_when_something_is_left_to_do() {
        const START: u64 = 100 * DAY_MS;
        let [major, minor, _] = numbers(CURRENT).unwrap();
        let next = format!("{major}.{}.0", minor + 1);
        let waits = |state: &State, mode, wait: u64| {
            assert!(!state.check_is_due(mode, START + wait - 1), "too early");
            assert!(state.check_is_due(mode, START + wait), "too late");
        };
        for mode in [UpdateMode::Notify, UpdateMode::Auto] {
            assert!(State::default().check_is_due(mode, START), "the first one");
            waits(&found(CURRENT, START), mode, DAY_MS);
            let mut unanswered = found(CURRENT, START);
            unanswered.checked_at_ms = START - 1;
            waits(&unanswered, mode, HOUR_MS);
            // A clock that was set back does not stop it for longer than that.
            assert!(found(CURRENT, START).check_is_due(mode, START - DAY_MS));
        }

        // Only `auto` has something left to do when there is a newer version.
        waits(&found(&next, START), UpdateMode::Notify, DAY_MS);
        waits(&found(&next, START), UpdateMode::Auto, HOUR_MS);
        let mut failed = found(&next, START);
        failed.failed = Some(Failure {
            version: next,
            at_ms: START,
            why: String::new(),
        });
        waits(&failed, UpdateMode::Auto, DAY_MS);
        let next_major = format!("{}.0.0", major + 1);
        waits(&found(&next_major, START), UpdateMode::Auto, DAY_MS);
    }

    #[test]
    fn what_another_conversation_did_first_is_not_done_again() {
        let temp = tempfile::TempDir::new().unwrap();
        let home = temp.path().display().to_string();
        let env = HashMap::from([("OPENVIKING_HOME".to_string(), home)]);
        let cfg = ResolvedConfig::load_with_env(Some(temp.path()), &env);
        let is_due = |state: &State| state.told_at_ms == 0;
        let is_overtaken = Cell::new(false);
        let claimed = State::claim(
            &cfg,
            |state| {
                let is_due = is_due(state);
                // The other one comes between the look and the lock.
                if !is_overtaken.replace(true) {
                    State::change(&cfg, |state| state.told_at_ms = 1).unwrap();
                }
                is_due
            },
            |state| state.told_at_ms = 2,
        );
        assert!(claimed.is_none());
        assert_eq!(State::load(&cfg).told_at_ms, 1);

        State::change(&cfg, |state| state.told_at_ms = 0).unwrap();
        let claim = || State::claim(&cfg, is_due, |state| state.told_at_ms = 3);
        assert_eq!(claim().unwrap().told_at_ms, 3);
        assert_eq!(State::load(&cfg).told_at_ms, 3);
        assert!(claim().is_none(), "it is done");
        // While the lock is busy nothing can be stored, so it is not done.
        State::change(&cfg, |state| state.told_at_ms = 0).unwrap();
        let lock = shared_dir(&cfg).join("locks").join("update-state.lock");
        let _held = config::try_acquire_exclusive_lock(&lock).unwrap().unwrap();
        assert!(claim().is_none());
        assert_eq!(State::load(&cfg).told_at_ms, 0);
    }

    /// Nobody else can update while it runs.
    #[cfg(unix)]
    #[test]
    fn a_program_that_hangs_is_stopped() {
        let temp = tempfile::TempDir::new().unwrap();
        let files = ["out", "err"].map(|name| temp.path().join(name));
        let mut hanging = Command::new("sleep");
        let start = Instant::now();
        let result = run_with_files(hanging.arg("60"), Duration::from_millis(50), &files);
        let why = "sleep did not finish within 0 s";
        assert_eq!(result, Err(why.to_string()));
        assert!(start.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn a_program_is_not_taken_from_the_workspace() {
        let temp = tempfile::TempDir::new().unwrap();
        let [first, second] = ["first", "second"].map(|name| temp.path().join(name));
        for place in [&first, &second] {
            fs::create_dir(place).unwrap();
        }
        let places = [PathBuf::new(), PathBuf::from("src"), first, second.clone()];
        // The tests run in the folder of this repository, which has a file of this name.
        assert!(Path::new("Cargo.toml").is_file() && Path::new("src/main.rs").is_file());
        for name in ["Cargo.toml", "main.rs"] {
            assert_eq!(first_program(&places, name), None);
        }
        fs::write(second.join("Cargo.toml"), "").unwrap();
        let program = first_program(&places, "Cargo.toml");
        assert_eq!(program, Some(second.join("Cargo.toml")));
    }
}
