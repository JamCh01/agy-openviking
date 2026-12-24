//! The plugin's data directories. agy gives each product its own
//! (`~/.gemini/<product>/plugin_data/<plugin>`); a run outside agy uses `~/.openviking/agy-plugin`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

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

fn find_in(state_dir: &Path, ov_home: &Path, home: Option<&Path>) -> Vec<DataDir> {
    let outside_agy = |path: PathBuf, active: bool| DataDir {
        path,
        active,
        host: None,
    };
    let active = canonical(state_dir);
    let mut found = vec![
        outside_agy(state_dir.to_path_buf(), true),
        outside_agy(ov_home.join("agy-plugin"), false),
    ];
    for product in home.map(|h| list(&h.join(".gemini"))).unwrap_or_default() {
        let host = product
            .file_name()
            .and_then(|name| Host::from_product_dir(&name.to_string_lossy()));
        found.extend(
            list(&product.join("plugin_data"))
                .into_iter()
                .filter(|dir| canonical(dir) == active || holds_ov_agy_data(dir))
                .map(|path| DataDir {
                    path,
                    active: false,
                    host,
                }),
        );
    }

    // Inside agy the active directory is also its product's, so it is found twice.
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

/// How many conversations `dir` has state for, and when one of them last changed.
#[must_use]
pub fn conversations(dir: &Path) -> (usize, Option<u64>) {
    let states = state_files(dir);
    let last_activity_ms = states
        .iter()
        .filter_map(|path| fs::metadata(path).ok()?.modified().ok())
        .filter_map(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
        .max();
    (states.len(), last_activity_ms)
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
    dir.join("wal").is_dir()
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
        fs::create_dir_all(dir.join("wal")).unwrap();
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
