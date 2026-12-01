use crate::model::{Event, LocalEntry, PendingLocal, RemoteEntry};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub struct Store {
    connection: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create state directory {}", parent.display()))?;
        }
        let connection = Connection::open(path)
            .with_context(|| format!("open state database {}", path.display()))?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS metadata (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS local_entries (
                path TEXT PRIMARY KEY,
                entry_type TEXT NOT NULL,
                size INTEGER NOT NULL,
                modified_unix_ns INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS remote_entries (
                path TEXT PRIMARY KEY,
                entry_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS pending (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );",
        )?;
        Ok(Self { connection })
    }

    pub fn initialized(&self) -> Result<bool> {
        Ok(self.metadata("provider")?.as_deref() == Some("dropbox") && self.cursor()?.is_some())
    }

    pub fn cursor(&self) -> Result<Option<String>> {
        self.metadata("dropbox_cursor")
    }

    pub fn set_cursor(&self, cursor: &str) -> Result<()> {
        if self.cursor()?.as_deref() == Some(cursor)
            && self.metadata("provider")?.as_deref() == Some("dropbox")
        {
            return Ok(());
        }
        let transaction = self.connection.unchecked_transaction()?;
        transaction.execute(
            "INSERT OR REPLACE INTO metadata(key, value) VALUES('version', '2'), ('provider', 'dropbox'), ('dropbox_cursor', ?1)",
            [cursor],
        )?;
        transaction.commit()?;
        Ok(())
    }

    fn metadata(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .connection
            .query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    pub fn local(&self, path: &str) -> Result<Option<LocalEntry>> {
        Ok(self
            .connection
            .query_row(
                "SELECT path, entry_type, size, modified_unix_ns FROM local_entries WHERE path = ?1",
                [path],
                |row| {
                    Ok(LocalEntry {
                        path: row.get(0)?,
                        entry_type: row.get(1)?,
                        size: row.get(2)?,
                        modified_unix_ns: row.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn local_all(&self) -> Result<BTreeMap<String, LocalEntry>> {
        let mut statement = self.connection.prepare(
            "SELECT path, entry_type, size, modified_unix_ns FROM local_entries ORDER BY path",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(LocalEntry {
                path: row.get(0)?,
                entry_type: row.get(1)?,
                size: row.get(2)?,
                modified_unix_ns: row.get(3)?,
            })
        })?;
        let mut result = BTreeMap::new();
        for row in rows {
            let entry = row?;
            result.insert(entry.path.clone(), entry);
        }
        Ok(result)
    }

    pub fn local_with_prefix(&self, path: &str) -> Result<Vec<LocalEntry>> {
        let escaped = path
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let like = format!("{escaped}/%");
        let mut statement = self.connection.prepare(
            "SELECT path, entry_type, size, modified_unix_ns FROM local_entries
             WHERE path = ?1 OR path LIKE ?2 ESCAPE '\\' ORDER BY path",
        )?;
        let rows = statement.query_map(params![path, like], |row| {
            Ok(LocalEntry {
                path: row.get(0)?,
                entry_type: row.get(1)?,
                size: row.get(2)?,
                modified_unix_ns: row.get(3)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn put_local(&self, entry: &LocalEntry) -> Result<()> {
        self.connection.execute(
            "INSERT OR REPLACE INTO local_entries(path, entry_type, size, modified_unix_ns) VALUES(?1, ?2, ?3, ?4)",
            params![entry.path, entry.entry_type, entry.size, entry.modified_unix_ns],
        )?;
        Ok(())
    }

    pub fn delete_local(&self, path: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM local_entries WHERE path = ?1", [path])?;
        Ok(())
    }

    pub fn replace_local(&mut self, entries: &BTreeMap<String, LocalEntry>) -> Result<()> {
        let transaction = self.connection.transaction()?;
        transaction.execute("DELETE FROM local_entries", [])?;
        for entry in entries.values() {
            transaction.execute(
                "INSERT INTO local_entries(path, entry_type, size, modified_unix_ns) VALUES(?1, ?2, ?3, ?4)",
                params![entry.path, entry.entry_type, entry.size, entry.modified_unix_ns],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn remote(&self, path: &str) -> Result<Option<RemoteEntry>> {
        let json: Option<String> = self
            .connection
            .query_row(
                "SELECT entry_json FROM remote_entries WHERE path = ?1",
                [path],
                |row| row.get(0),
            )
            .optional()?;
        json.map(|value| serde_json::from_str(&value).context("decode remote entry"))
            .transpose()
    }

    pub fn remote_all(&self) -> Result<BTreeMap<String, RemoteEntry>> {
        let mut statement = self
            .connection
            .prepare("SELECT path, entry_json FROM remote_entries ORDER BY path")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut result = BTreeMap::new();
        for row in rows {
            let (path, json) = row?;
            let mut entry: RemoteEntry =
                serde_json::from_str(&json).context("decode remote entry")?;
            entry.path = path.clone();
            result.insert(path, entry);
        }
        Ok(result)
    }

    pub fn put_remote(&self, path: &str, entry: &RemoteEntry) -> Result<()> {
        let mut value = entry.clone();
        value.path = path.to_owned();
        self.connection.execute(
            "INSERT OR REPLACE INTO remote_entries(path, entry_json) VALUES(?1, ?2)",
            params![path, serde_json::to_string(&value)?],
        )?;
        Ok(())
    }

    pub fn delete_remote(&self, path: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM remote_entries WHERE path = ?1", [path])?;
        Ok(())
    }

    pub fn replace_remote(&mut self, entries: &[RemoteEntry]) -> Result<()> {
        let transaction = self.connection.transaction()?;
        transaction.execute("DELETE FROM remote_entries", [])?;
        for entry in entries {
            transaction.execute(
                "INSERT INTO remote_entries(path, entry_json) VALUES(?1, ?2)",
                params![entry.path, serde_json::to_string(entry)?],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    fn pending<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let value: Option<String> = self
            .connection
            .query_row("SELECT value FROM pending WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?;
        value
            .map(|json| serde_json::from_str(&json).context("decode pending state"))
            .transpose()
    }

    fn set_pending<T: serde::Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.connection.execute(
            "INSERT OR REPLACE INTO pending(key, value) VALUES(?1, ?2)",
            params![key, serde_json::to_string(value)?],
        )?;
        Ok(())
    }

    fn clear_pending(&self, key: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM pending WHERE key = ?1", [key])?;
        Ok(())
    }

    pub fn pending_local(&self) -> Result<Option<PendingLocal>> {
        self.pending("local")
    }

    pub fn set_pending_local(&self, value: &PendingLocal) -> Result<()> {
        self.set_pending("local", value)
    }

    pub fn clear_pending_local(&self) -> Result<()> {
        self.clear_pending("local")
    }

    pub fn pending_remote(&self) -> Result<Option<Event>> {
        self.pending("remote")
    }

    pub fn set_pending_remote(&self, value: &Event) -> Result<()> {
        self.set_pending("remote", value)
    }

    pub fn clear_pending_remote(&self) -> Result<()> {
        self.clear_pending("remote")
    }

    #[cfg(test)]
    fn total_changes(&self) -> u64 {
        self.connection.total_changes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_only_the_changed_path() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("state.sqlite")).unwrap();
        store
            .replace_local(&BTreeMap::from([
                (
                    "a".into(),
                    LocalEntry {
                        path: "a".into(),
                        entry_type: "file".into(),
                        size: 1,
                        modified_unix_ns: 1,
                    },
                ),
                (
                    "b".into(),
                    LocalEntry {
                        path: "b".into(),
                        entry_type: "file".into(),
                        size: 1,
                        modified_unix_ns: 1,
                    },
                ),
            ]))
            .unwrap();
        store
            .put_local(&LocalEntry {
                path: "a".into(),
                entry_type: "file".into(),
                size: 2,
                modified_unix_ns: 2,
            })
            .unwrap();
        let entries = store.local_all().unwrap();
        assert_eq!(entries["a"].size, 2);
        assert_eq!(entries["b"].size, 1);
    }

    #[test]
    fn identical_dropbox_cursor_does_not_write() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("state.sqlite")).unwrap();
        store.set_cursor("cursor-7").unwrap();
        let changes = store.total_changes();
        store.set_cursor("cursor-7").unwrap();
        assert_eq!(store.total_changes(), changes);
    }

    #[test]
    fn cloudflare_metadata_is_not_treated_as_dropbox_state() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("state.sqlite")).unwrap();
        store.connection.execute(
            "INSERT INTO metadata(key, value) VALUES('version', '1'), ('epoch', 'old'), ('last_seq', '9')",
            [],
        ).unwrap();
        assert!(!store.initialized().unwrap());
    }

    #[test]
    #[ignore = "explicit 100k-entry scalability check"]
    fn stores_one_hundred_thousand_entries_incrementally() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("state.sqlite")).unwrap();
        let entries = (0..100_000)
            .map(|index| {
                let path = format!("folder-{}/file-{index}.txt", index / 100);
                (
                    path.clone(),
                    LocalEntry {
                        path,
                        entry_type: "file".into(),
                        size: index,
                        modified_unix_ns: index,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        store.replace_local(&entries).unwrap();
        let changes = store.total_changes();
        store
            .put_local(&LocalEntry {
                path: "folder-500/file-50000.txt".into(),
                entry_type: "file".into(),
                size: 999_999,
                modified_unix_ns: 999_999,
            })
            .unwrap();
        assert_eq!(store.total_changes(), changes + 1);
        assert_eq!(store.local_all().unwrap().len(), 100_000);
    }
}
