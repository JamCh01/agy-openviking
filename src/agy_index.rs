//! agy's index of its conversations, `~/.gemini/<product>/conversation_summaries.db` (`SQLite`). It
//! knows what a transcript does not say: the folder a conversation ran in, its title and its parent.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use rusqlite::{Connection, OpenFlags};
use url::Url;

/// What agy remembers about one conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    /// The first folder of its workspace.
    pub folder: Option<PathBuf>,
    pub title: String,
    /// The conversation that started this one, for a subagent.
    pub parent: Option<String>,
}

/// Every conversation in the index of the agy product at `product`, by its id. Nothing is written,
/// not even next to the file.
pub fn read(product: &Path) -> Result<HashMap<String, Summary>> {
    let path = product.join("conversation_summaries.db");
    if !path.is_file() {
        return Err(anyhow!("agy has no index at {}", path.display()));
    }
    let context = || format!("cannot read agy's index at {}", path.display());
    let db = open(&path).with_context(context)?;
    let rows = || -> rusqlite::Result<HashMap<String, Summary>> {
        db.prepare(
            "SELECT conversation_id, workspace_uris, title, parent_conversation_id \
             FROM conversation_summaries",
        )?
        .query_map([], |row| {
            let uris: String = row.get(1)?;
            let parent: String = row.get(3)?;
            let summary = Summary {
                folder: first_folder(&uris),
                title: row.get(2)?,
                parent: Some(parent).filter(|id| !id.is_empty()),
            };
            Ok((row.get(0)?, summary))
        })?
        .collect()
    };
    rows().with_context(context)
}

/// While agy has the file open, its newest rows are in a log next to it, which an ordinary
/// read-only connection reads as well. Without agy there is no log. An ordinary connection would
/// create one and leave it there, so the file is then read as one that nobody changes.
fn open(path: &Path) -> Result<Connection> {
    let mut url = Url::from_file_path(path).map_err(|()| anyhow!("not an absolute path"))?;
    let in_use = ["-wal", "-shm"].iter().all(|suffix| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        Path::new(&name).is_file()
    });
    if !in_use {
        url.set_query(Some("immutable=1"));
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    Ok(Connection::open_with_flags(url.as_str(), flags)?)
}

/// The first local folder in a JSON list of `file://` URLs.
fn first_folder(uris: &str) -> Option<PathBuf> {
    let uris: Vec<String> = serde_json::from_str(uris).ok()?;
    uris.iter()
        .find_map(|uri| Url::parse(uri).ok()?.to_file_path().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(product: &Path, rows: &[(&str, &str, &str, &str)]) -> Connection {
        let db = Connection::open(product.join("conversation_summaries.db")).unwrap();
        db.pragma_update(None, "journal_mode", "wal").unwrap();
        db.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id text, title text NOT NULL, \
             step_count integer, workspace_uris text NOT NULL, \
             parent_conversation_id text NOT NULL DEFAULT '', PRIMARY KEY (conversation_id))",
        )
        .unwrap();
        for (id, title, uris, parent) in rows {
            db.execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, 3, ?3, ?4)",
                [id, title, uris, parent],
            )
            .unwrap();
        }
        db
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    #[cfg(unix)]
    fn a_conversation_has_a_folder_a_title_and_maybe_a_parent() {
        let dir = tempfile::tempdir().unwrap();
        let rows = [
            (
                "a",
                "Fix it",
                r#"["file:///w/my%20app","file:///w/other"]"#,
                "",
            ),
            (
                "b",
                "",
                r#"["vscode-remote://host/w","file:///w/%E9%A1%B9"]"#,
                "a",
            ),
            ("c", "no folder", "[]", ""),
            ("d", "broken", "file:///w", ""),
        ];
        drop(index(dir.path(), &rows));
        let found = read(dir.path()).unwrap();
        let summary = |folder: Option<&str>, title: &str, parent: Option<&str>| Summary {
            folder: folder.map(PathBuf::from),
            title: title.into(),
            parent: parent.map(str::to_string),
        };
        assert_eq!(found.len(), 4);
        assert_eq!(found["a"], summary(Some("/w/my app"), "Fix it", None));
        assert_eq!(found["b"], summary(Some("/w/项"), "", Some("a")));
        assert_eq!(found["c"], summary(None, "no folder", None));
        assert_eq!(found["d"], summary(None, "broken", None));
    }

    /// agy keeps the file open while it runs, and new rows then are in the log only.
    #[test]
    fn rows_agy_just_wrote_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let agy = index(dir.path(), &[("a", "one", "[]", "")]);
        assert!(dir.path().join("conversation_summaries.db-wal").exists());
        assert_eq!(read(dir.path()).unwrap().len(), 1);
        agy.execute(
            "INSERT INTO conversation_summaries VALUES ('b', 'two', 3, '[]', '')",
            [],
        )
        .unwrap();
        assert_eq!(read(dir.path()).unwrap().len(), 2);
    }

    #[test]
    fn reading_leaves_the_files_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let agy = index(dir.path(), &[("a", "one", "[]", "")]);
        let in_use = files(dir.path());
        assert_eq!(in_use.len(), 3);
        read(dir.path()).unwrap();
        assert_eq!(files(dir.path()), in_use);
        drop(agy);
        assert_eq!(files(dir.path()), ["conversation_summaries.db"]);
        assert_eq!(read(dir.path()).unwrap().len(), 1);
        assert_eq!(files(dir.path()), ["conversation_summaries.db"]);
    }

    #[test]
    fn a_folder_name_cannot_change_how_the_file_is_opened() {
        let dir = tempfile::tempdir().unwrap();
        let product = dir.path().join("a?mode=memory#b%20c");
        std::fs::create_dir(&product).unwrap();
        drop(index(&product, &[("a", "one", "[]", "")]));
        assert_eq!(read(&product).unwrap().len(), 1);
    }

    #[test]
    fn a_missing_or_different_index_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = |dir: &Path| format!("{:#}", read(dir).unwrap_err());
        assert!(error(dir.path()).contains("agy has no index at"));
        let db = Connection::open(dir.path().join("conversation_summaries.db")).unwrap();
        db.execute_batch("CREATE TABLE conversation_summaries (conversation_id text)")
            .unwrap();
        drop(db);
        assert!(error(dir.path()).contains("no such column"));
        std::fs::write(
            dir.path().join("conversation_summaries.db"),
            "not a database",
        )
        .unwrap();
        assert!(error(dir.path()).contains("cannot read agy's index at"));
    }
}
