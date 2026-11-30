//! SQLite state: one row per source file, plus one row describing the sync (roots, last scan).
use anyhow::{bail, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::path::Path;
use std::time::Duration;

pub struct Database {
    pub conn: Connection,
}

/// A file to transfer, as stored in the backlog
pub struct PendingFile {
    pub source_path: String,
    pub dest_path: String,
}

/// The sync row: roots and the outcome of the last completed scan
pub struct SyncInfo {
    pub source_root: String,
    pub dest_root: String,
    pub scan_completed_at: Option<i64>,
    pub scan_errors: i64,
}

impl Database {
    /// Opens (creating if needed) and migrates the database. WAL lets other processes read it
    /// while a run writes; the busy timeout covers their short read locks.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let db = Self::connect(path)?;
        db.use_wal()?;
        db.migrate()?;
        Ok(db)
    }

    pub fn use_wal(&self) -> Result<()> {
        Ok(self.conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?)
    }

    /// Opens without migrating or changing the journal mode: `check_roots` migrates once the
    /// database is known to belong to the given roots
    pub fn connect<P: AsRef<Path>>(path: P) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(60))?;
        Ok(Self { conn })
    }

    /// Creates the tables, or adds what a database of an earlier version lacks
    pub fn migrate(&self) -> Result<()> {
        let conn = &self.conn;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS files (
                source_path TEXT PRIMARY KEY,
                dest_path TEXT NOT NULL,
                created_date INTEGER,
                changed_date INTEGER,
                modified_date INTEGER,
                permissions INTEGER,
                hash TEXT,
                size INTEGER,
                status TEXT NOT NULL DEFAULT 'pending'
            );
            CREATE INDEX IF NOT EXISTS idx_files_status ON files(status);
            CREATE TABLE IF NOT EXISTS sync (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                source_root TEXT NOT NULL,
                dest_root TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                scan_completed_at INTEGER,
                scan_errors INTEGER NOT NULL DEFAULT 0
            );",
        )?;
        // Databases of earlier versions lack this column
        if !has_last_error(conn)? {
            conn.execute_batch("ALTER TABLE files ADD COLUMN last_error TEXT")?;
        }
        Ok(())
    }

    /// Opens without writing anything, for --status; works on databases of earlier versions.
    pub fn open_read_only<P: AsRef<Path>>(path: P) -> Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(60))?;
        Ok(Self { conn })
    }

    /// Binds the database to its roots. A database of an earlier version (no sync row) is
    /// accepted only if every recorded path lies under the given roots; only then is it
    /// migrated and are the roots stored. Returns true when the roots were stored now (first
    /// run of this database).
    pub fn check_roots(&self, source_root: &str, dest_root: &str) -> Result<bool> {
        if let Some(info) = self.sync_info()? {
            if info.source_root != source_root || info.dest_root != dest_root {
                bail!(
                    "Database belongs to another sync: stored {} -> {}, given {} -> {}",
                    info.source_root,
                    info.dest_root,
                    source_root,
                    dest_root
                );
            }
            return Ok(false);
        }
        if table_exists(&self.conn, "files")? {
            let outside: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM files
                 WHERE substr(source_path, 1, length(?1) + 1) <> ?1 || '/'
                    OR substr(dest_path, 1, length(?2) + 1) <> ?2 || '/'",
                params![source_root, dest_root],
                |r| r.get(0),
            )?;
            if outside > 0 {
                bail!("Database has {} records outside {} -> {}", outside, source_root, dest_root);
            }
        }
        // Migration and roots together, or neither
        self.conn.execute_batch("SAVEPOINT bind")?;
        let result = self.migrate().and_then(|()| {
            self.conn.execute(
                "INSERT INTO sync (id, source_root, dest_root, created_at) VALUES (1, ?1, ?2, unixepoch())",
                params![source_root, dest_root],
            )?;
            Ok(())
        });
        if result.is_err() {
            let _ = self.conn.execute_batch("ROLLBACK TO bind");
        }
        self.conn.execute_batch("RELEASE bind")?;
        result.map(|()| true)
    }

    /// The sync row, if any (None also for a read-only database of an earlier version)
    pub fn sync_info(&self) -> Result<Option<SyncInfo>> {
        if !table_exists(&self.conn, "sync")? {
            return Ok(None);
        }
        Ok(self
            .conn
            .query_row(
                "SELECT source_root, dest_root, scan_completed_at, scan_errors FROM sync",
                [],
                |r| {
                    Ok(SyncInfo {
                        source_root: r.get(0)?,
                        dest_root: r.get(1)?,
                        scan_completed_at: r.get(2)?,
                        scan_errors: r.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    /// Files and bytes per status
    pub fn counts(&self) -> Result<Vec<(String, u64, u64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT status, COUNT(*), TOTAL(size) FROM files GROUP BY status ORDER BY status",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get::<_, i64>(1)? as u64, r.get::<_, f64>(2)? as u64))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Number and total bytes of pending files
    pub fn pending(&self) -> Result<(u64, u64)> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*), TOTAL(size) FROM files WHERE status = 'pending'",
            [],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, f64>(1)? as u64)),
        )?)
    }

    /// Up to `limit` pending files with rowid greater than `after`, in rowid order
    pub fn pending_page(&self, after: i64, limit: i64) -> Result<Vec<(i64, PendingFile)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT rowid, source_path, dest_path FROM files
             WHERE status = 'pending' AND rowid > ?1 ORDER BY rowid LIMIT ?2",
        )?;
        let rows = stmt.query_map([after, limit], |r| {
            Ok((r.get(0)?, PendingFile { source_path: r.get(1)?, dest_path: r.get(2)? }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Failed files with their errors (none in a database of an earlier version)
    pub fn failed_files(&self) -> Result<Vec<(String, Option<String>)>> {
        if !has_last_error(&self.conn)? {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT source_path, last_error FROM files WHERE status = 'failed' ORDER BY source_path",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn mark_synced(&self, source_path: &str, hash: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE files SET status = 'synced', hash = ?2, last_error = NULL WHERE source_path = ?1",
            params![source_path, hash],
        )?;
        Ok(())
    }

    pub fn mark_failed(&self, source_path: &str, error: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE files SET status = 'failed', last_error = ?2 WHERE source_path = ?1",
            params![source_path, error],
        )?;
        Ok(())
    }

    pub fn get_file_hash(&self, source_path: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT hash FROM files WHERE source_path = ?1", [source_path], |r| r.get(0))
            .optional()?
            .flatten())
    }
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    Ok(conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1", [name], |r| r.get(0))?)
}

fn has_last_error(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('files') WHERE name = 'last_error'",
        [],
        |r| r.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_migrates_old_database_and_binds_roots() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("old.db");
        // Schema and data as written by the earlier version
        let old = Connection::open(&path)?;
        old.execute_batch(
            "CREATE TABLE files (source_path TEXT PRIMARY KEY, dest_path TEXT NOT NULL,
                created_date INTEGER, changed_date INTEGER, modified_date INTEGER,
                permissions INTEGER, hash TEXT, size INTEGER, status TEXT NOT NULL DEFAULT 'pending');
             INSERT INTO files VALUES ('/src/a.bin', '/dst/a.bin', 1, 2, 2, 420, 'cafe', 10, 'synced');
             INSERT INTO files VALUES ('/src/gone.pdf', '/dst/gone.pdf', 1, 2, 2, 420, NULL, 7, 'pending');",
        )?;
        drop(old);

        let db = Database::connect(&path)?;
        // Roots that do not contain the records are refused, at a path-component boundary,
        // and the database is left as the earlier version wrote it
        assert!(db.check_roots("/sr", "/dst").is_err());
        assert!(db.check_roots("/src", "/ds").is_err());
        assert!(!table_exists(&db.conn, "sync")? && !has_last_error(&db.conn)?);
        db.check_roots("/src", "/dst")?;
        assert_eq!(db.get_file_hash("/src/a.bin")?.as_deref(), Some("cafe"));
        assert_eq!(db.pending()?, (1, 7));
        // Once bound, other roots are refused
        let err = db.check_roots("/other", "/dst").unwrap_err().to_string();
        assert!(err.contains("stored /src -> /dst"), "{}", err);
        db.mark_failed("/src/gone.pdf", "not found")?;
        assert_eq!(
            db.failed_files()?,
            vec![("/src/gone.pdf".to_string(), Some("not found".to_string()))]
        );
        Ok(())
    }
}
