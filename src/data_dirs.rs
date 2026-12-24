//! The plugin's data directories. agy gives each product its own
//! (`~/.gemini/<product>/plugin_data/<plugin>`); a run outside agy uses `~/.openviking/agy-plugin`.

use std::cmp::Reverse;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::cli::HostArg;
use crate::config::{self, ResolvedConfig};
use crate::wire::ConversationState;

/// The agy product a data directory belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    Cli,
    Desktop,
    Ide,
}

impl Host {
    /// Reads a product directory's name under `~/.gemini`.
    fn from_product_dir(name: &str) -> Option<Self> {
        match name {
            "antigravity-cli" => Some(Self::Cli),
            "antigravity" => Some(Self::Desktop),
            "antigravity-ide" => Some(Self::Ide),
            _ => None,
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Desktop => "desktop",
            Self::Ide => "ide",
        }
    }
}

/// One plugin data directory on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataDir {
    pub path: PathBuf,
    /// The one this process reads and writes.
    pub active: bool,
    /// `None` outside agy, and for a product this version does not know.
    pub host: Option<Host>,
}

/// The data directories worth looking at: the one this process uses, the default outside agy,
/// and every agy product directory that holds this plugin's files.
#[must_use]
pub fn find(cfg: &ResolvedConfig) -> Vec<DataDir> {
    find_in(
        &cfg.state_dir,
        &cfg.ov_home_dir,
        dirs::home_dir().as_deref(),
    )
}

/// The data directories that have state for the conversation, the most recently written first.
#[must_use]
pub fn holding(cfg: &ResolvedConfig, conversation_id: &str) -> Vec<DataDir> {
    let state_file = cfg.state_file_path(conversation_id);
    let Ok(in_data_dir) = state_file.strip_prefix(&cfg.state_dir) else {
        return Vec::new();
    };
    let mut held: Vec<_> = find(cfg)
        .into_iter()
        .filter_map(|dir| {
            let written = fs::metadata(dir.path.join(in_data_dir)).ok()?.modified();
            Some((written.ok()?, dir))
        })
        .collect();
    held.sort_by_key(|(written, _)| Reverse(*written));
    held.into_iter().map(|(_, dir)| dir).collect()
}

/// The data directories that `status` and `doctor` read, by the first rule that applies. Only
/// `--host all` yields more than one, the product that was active last first. The error is for a
/// `--host` whose product has no data.
pub fn choose(cfg: &ResolvedConfig, host: Option<HostArg>) -> Result<Vec<DataDir>, String> {
    let outside_agy = || {
        let path = cfg.ov_home_dir.join("agy-plugin");
        DataDir {
            active: path == cfg.state_dir,
            path,
            host: None,
        }
    };
    // 1. `--host`.
    if let Some(host) = host {
        let mut dirs = products(cfg);
        let product = match host {
            HostArg::Cli => Host::Cli,
            HostArg::Desktop => Host::Desktop,
            HostArg::Ide => Host::Ide,
            HostArg::All => {
                if dirs.is_empty() {
                    dirs.push(outside_agy());
                }
                return Ok(dirs);
            }
        };
        let dir = dirs.into_iter().find(|dir| dir.host == Some(product));
        return dir.map(|dir| vec![dir]).ok_or_else(|| {
            format!(
                "no plugin data for --host {}: the plugin has not run in that agy product",
                product.label()
            )
        });
    }
    // 2. A variable that names the directory.
    if cfg.state_dir_from_env {
        return Ok(find(cfg).into_iter().filter(|dir| dir.active).collect());
    }
    // 3. The conversation whose agent runs this command in its shell.
    let conversation = std::env::var("ANTIGRAVITY_CONVERSATION_ID").unwrap_or_default();
    let of_conversation = match conversation.trim() {
        "" => None,
        id => holding(cfg, id).into_iter().next(),
    };
    let dir = of_conversation
        // 4. The product with the newest conversation state.
        .or_else(|| {
            let mut dirs = products(cfg).into_iter();
            dirs.find(|dir| conversations(&dir.path).0 > 0)
        })
        // 5. The directory of runs outside agy.
        .unwrap_or_else(outside_agy);
    Ok(vec![dir])
}

/// Every agy product with conversations on this machine, as its directory and the one where the
/// plugin keeps its state for that product: `None` when it has never run there.
#[must_use]
pub fn with_conversations(cfg: &ResolvedConfig) -> Vec<(PathBuf, Option<PathBuf>)> {
    let named = cfg.state_dir_from_env.then(|| cfg.state_dir.clone());
    let own = products(cfg);
    let mut found: Vec<PathBuf> = dirs::home_dir()
        .map(|home| list(&home.join(".gemini")))
        .unwrap_or_default();
    found.retain(|product| product.join("brain").is_dir());
    found.sort();
    let state_dir = |product: &Path| {
        let own = own.iter().find(|dir| dir.path.starts_with(product));
        named.clone().or_else(|| Some(own?.path.clone()))
    };
    found
        .into_iter()
        .map(|product| (product.clone(), state_dir(&product)))
        .collect()
}

/// The directories of agy's products, the one with the newest conversation state first.
fn products(cfg: &ResolvedConfig) -> Vec<DataDir> {
    let mut dirs = unique(products_in(&cfg.state_dir, dirs::home_dir().as_deref()));
    dirs.sort_by_cached_key(|dir| (Reverse(conversations(&dir.path).1), dir.path.clone()));
    dirs
}

fn find_in(state_dir: &Path, ov_home: &Path, home: Option<&Path>) -> Vec<DataDir> {
    let outside_agy = |path: PathBuf, active: bool| DataDir {
        path,
        active,
        host: None,
    };
    let mut found = vec![
        outside_agy(state_dir.to_path_buf(), true),
        outside_agy(ov_home.join("agy-plugin"), false),
    ];
    // Inside agy the active directory is also its product's, so it is found twice.
    found.extend(products_in(state_dir, home));
    unique(found)
}

/// Every agy product directory that holds this plugin's files or is the active one.
fn products_in(state_dir: &Path, home: Option<&Path>) -> Vec<DataDir> {
    let active_dir = canonical(state_dir);
    let mut found = Vec::new();
    for product in home.map(|h| list(&h.join(".gemini"))).unwrap_or_default() {
        let host = product
            .file_name()
            .and_then(|name| Host::from_product_dir(&name.to_string_lossy()));
        for path in list(&product.join("plugin_data")) {
            let active = canonical(&path) == active_dir;
            if active || holds_ov_agy_data(&path) {
                found.push(DataDir { path, active, host });
            }
        }
    }
    found
}

/// Keeps the first entry of each directory, with the product another entry knows.
fn unique(found: Vec<DataDir>) -> Vec<DataDir> {
    let mut unique: Vec<(PathBuf, DataDir)> = Vec::new();
    for dir in found {
        let key = canonical(&dir.path);
        match unique.iter_mut().find(|(seen, _)| *seen == key) {
            Some((_, kept)) => kept.host = kept.host.or(dir.host),
            None => unique.push((key, dir)),
        }
    }
    unique.into_iter().map(|(_, dir)| dir).collect()
}

/// Every conversation `dir` has state for, with the time it was last active.
#[must_use]
pub fn states(dir: &Path) -> Vec<(ConversationState, u64)> {
    state_files(dir)
        .into_iter()
        .filter_map(|path| {
            let state = config::read_json_optional::<ConversationState>(&path)?;
            let active = state.updated_at_ms.or_else(|| written_ms(&path));
            Some((state, active.unwrap_or(0)))
        })
        .filter(|(state, _)| !state.conversation_id.is_empty())
        .collect()
}

/// How many conversations `dir` has state for, and when one of them last changed.
#[must_use]
pub fn conversations(dir: &Path) -> (usize, Option<u64>) {
    let states = state_files(dir);
    let last_activity_ms = states.iter().filter_map(|path| written_ms(path)).max();
    (states.len(), last_activity_ms)
}

fn written_ms(path: &Path) -> Option<u64> {
    let time = fs::metadata(path).ok()?.modified().ok()?;
    let since = time.duration_since(UNIX_EPOCH).ok()?;
    Some(u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

fn state_files(dir: &Path) -> Vec<PathBuf> {
    list(&dir.join("state"))
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect()
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn list(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect()
}

fn holds_ov_agy_data(dir: &Path) -> bool {
    dir.join("wal/pending.jsonl").is_file()
        || list(&dir.join("wal"))
            .iter()
            .any(|scope| scope.join("pending.jsonl").is_file())
        || dir.join("last-recall.json").is_file()
        || dir.join("last-capture.json").is_file()
        || list(&dir.join("bin")).iter().any(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("ov-agy-v"))
        })
        // Other plugins keep a `state` directory too, so a few files are read to tell.
        || state_files(dir).iter().take(5).any(|path| {
            config::read_json_optional::<ConversationState>(path)
                .is_some_and(|state| state.ov_session_id.starts_with("agy-"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_dir(home: &Path, product: &str, plugin: &str) -> PathBuf {
        let dir = home
            .join(".gemini")
            .join(product)
            .join("plugin_data")
            .join(plugin);
        fs::create_dir_all(dir.join("wal/0123abcd")).unwrap();
        fs::write(dir.join("wal/0123abcd/pending.jsonl"), "").unwrap();
        dir
    }

    #[test]
    fn each_product_directory_is_found_once_with_its_host() {
        let home = tempfile::TempDir::new().unwrap();
        let ov_home = home.path().join(".openviking");
        let cli = data_dir(home.path(), "antigravity-cli", "openviking");
        let desktop = data_dir(home.path(), "antigravity", "openviking");
        let unknown = data_dir(home.path(), "antigravity-next", "openviking");
        let other_plugin = home.path().join(".gemini/antigravity/plugin_data/swarm");
        fs::create_dir_all(other_plugin.join("state")).unwrap();
        fs::create_dir_all(other_plugin.join("wal")).unwrap();
        fs::write(other_plugin.join("wal/log"), "").unwrap();

        // Inside agy: the active directory is the CLI's own.
        let mut found: Vec<(PathBuf, bool, Option<Host>)> =
            find_in(&cli, &ov_home, Some(home.path()))
                .into_iter()
                .map(|dir| (dir.path, dir.active, dir.host))
                .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        let mut expected = vec![
            (cli, true, Some(Host::Cli)),
            (desktop, false, Some(Host::Desktop)),
            (unknown, false, None),
            (ov_home.join("agy-plugin"), false, None),
        ];
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(found, expected);
    }

    /// A first conversation whose recall and capture had nothing to do leaves only its state, and
    /// the directory of a fresh install not even that.
    #[test]
    fn a_directory_is_known_by_its_conversation_state_and_the_active_one_by_its_path() {
        let home = tempfile::TempDir::new().unwrap();
        let ov_home = home.path().join(".openviking");
        let plugin_data = |product: &str, plugin: &str| {
            let dir = home
                .path()
                .join(".gemini")
                .join(product)
                .join("plugin_data")
                .join(plugin);
            fs::create_dir_all(dir.join("state")).unwrap();
            dir
        };
        let fresh_cli = plugin_data("antigravity-cli", "openviking");
        let desktop = plugin_data("antigravity", "openviking");
        let state = crate::wire::ConversationState::new("c");
        fs::write(
            desktop.join("state/c.json"),
            serde_json::to_string(&state).unwrap(),
        )
        .unwrap();
        let other_plugin = plugin_data("antigravity", "swarm");
        fs::write(other_plugin.join("state/c.json"), r#"{"agents":3}"#).unwrap();

        let found: Vec<(PathBuf, Option<Host>)> = find_in(&fresh_cli, &ov_home, Some(home.path()))
            .into_iter()
            .map(|dir| (dir.path, dir.host))
            .collect();
        assert_eq!(
            found,
            [
                (fresh_cli, Some(Host::Cli)),
                (ov_home.join("agy-plugin"), None),
                (desktop, Some(Host::Desktop)),
            ]
        );
    }

    #[test]
    fn conversations_counts_state_files_only() {
        let dir = tempfile::TempDir::new().unwrap();
        assert_eq!(conversations(dir.path()), (0, None));
        let state = dir.path().join("state");
        fs::create_dir_all(&state).unwrap();
        for (name, age_secs) in [("a.json", 7200), ("b.json", 60), ("b.json.tmp.1", 0)] {
            let file = fs::File::create(state.join(name)).unwrap();
            file.set_modified(
                std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs),
            )
            .unwrap();
        }
        let (count, last) = conversations(dir.path());
        let newest = fs::metadata(state.join("b.json"))
            .unwrap()
            .modified()
            .unwrap();
        let expected = newest.duration_since(UNIX_EPOCH).unwrap().as_millis();
        assert_eq!((count, last.map(u128::from)), (2, Some(expected)));
    }
}
