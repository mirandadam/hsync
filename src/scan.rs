//! Scan: both trees are walked in parallel into temporary tables, and SQL updates the backlog
//! in one transaction, so that an interrupted scan leaves the previous state intact.
use crate::db::Database;
use crate::utils::{is_reserved, probe_dest, probe_source, Logger};
use anyhow::{bail, Result};
use filetime::FileTime;
use rusqlite::params;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use unicode_normalization::UnicodeNormalization;
use walkdir::WalkDir;

/// One file found by a walk: side (true = source), relative path, its folded form, mtime,
/// atime, size, mode
type Entry = (bool, String, String, i64, i64, u64, u32);

/// A path as a case-insensitive share compares it: Unicode lowercase, NFC. SQLite's NOCASE
/// folds only ASCII, so `ação.txt` and `AÇÃO.TXT` would differ there.
pub fn fold(rel: &str) -> String {
    rel.to_lowercase().nfc().collect()
}

pub struct ScanOutcome {
    pub source_files: u64,
    pub dest_files: u64,
    pub pending: u64,
    /// Entries of either tree that could not be read
    pub errors: u64,
}

/// Runs the scan. It must run inside a transaction of the caller, who commits it, or rolls it
/// back for a dry run or on error. The temporary tables `src` and `dst` (relative path, mtime,
/// size) stay available for cleanup. `marker_expected` is false only in a dry run of a new
/// database, which does not create the destination marker.
pub fn run_scan(
    source_dir: &Path,
    dest_dir: &Path,
    db: &Database,
    logger: &Logger,
    accept_source_shrink: bool,
    progress_interval: Duration,
    marker_expected: bool,
) -> Result<ScanOutcome> {
    db.conn.execute_batch(
        "DROP TABLE IF EXISTS temp.src; DROP TABLE IF EXISTS temp.dst;
         CREATE TEMP TABLE src (rel TEXT PRIMARY KEY, fold TEXT, mtime INTEGER, atime INTEGER, size INTEGER, mode INTEGER);
         CREATE TEMP TABLE dst (rel TEXT PRIMARY KEY, fold TEXT, mtime INTEGER, size INTEGER);
         CREATE INDEX temp.src_fold ON src (fold);",
    )?;

    let (tx, rx) = mpsc::sync_channel::<Entry>(10_000);
    let (src_tx, dst_tx) = (tx.clone(), tx);
    let (s, d) = (source_dir.to_path_buf(), dest_dir.to_path_buf());
    let (log_s, log_d) = (logger.clone(), logger.clone());
    let source_walk = thread::spawn(move || walk(&s, true, src_tx, &log_s));
    let dest_walk = thread::spawn(move || walk(&d, false, dst_tx, &log_d));

    let mut insert_src = db.conn.prepare("INSERT INTO src VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?;
    let mut insert_dst = db.conn.prepare("INSERT INTO dst VALUES (?1, ?2, ?3, ?4)")?;
    let (mut source_files, mut dest_files) = (0u64, 0u64);
    let mut last_progress = Instant::now();
    for (is_source, rel, folded, mtime, atime, size, mode) in rx {
        if is_source {
            insert_src.execute(params![rel, folded, mtime, atime, size, mode])?;
            source_files += 1;
        } else {
            insert_dst.execute(params![rel, folded, mtime, size])?;
            dest_files += 1;
        }
        if last_progress.elapsed() >= progress_interval {
            last_progress = Instant::now();
            logger.emit(&format!("PROGRESS phase=scan source_files={} dest_files={}", source_files, dest_files));
        }
    }
    let errors = source_walk.join().unwrap() + dest_walk.join().unwrap();

    // A root that went during the walk read as empty or partial: the scan is not trusted
    if let Err(e) = probe_source(source_dir).and_then(|()| probe_dest(dest_dir, marker_expected)) {
        bail!("Scan abandoned, a root became unavailable during it: {}", e);
    }
    // Source guard: an unmounted share is an empty, readable directory
    let known: u64 = db.conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
    if source_files * 2 < known && !accept_source_shrink {
        bail!(
            "Scan refused: the source has {} files, fewer than half of the {} the database knows \
             (unmounted?); run with --accept-source-shrink if this is expected",
            source_files,
            known
        );
    }

    let src_root = source_dir.to_str().unwrap();
    let dst_root = dest_dir.to_str().unwrap();
    // Every source file gets a record: synced if the destination matches by mtime and size,
    // pending otherwise; the hash is kept when mtime and size did not change
    db.conn.execute(
        "INSERT INTO files (source_path, dest_path, created_date, changed_date, modified_date,
                            permissions, hash, size, status, last_error)
         SELECT ?1 || '/' || s.rel, ?2 || '/' || s.rel, s.atime, s.mtime, s.mtime, s.mode, NULL, s.size,
                CASE WHEN d.mtime = s.mtime AND d.size = s.size THEN 'synced' ELSE 'pending' END, NULL
         FROM src s LEFT JOIN dst d ON d.rel = s.rel
         WHERE true
         ON CONFLICT (source_path) DO UPDATE SET
             dest_path = excluded.dest_path, created_date = excluded.created_date,
             changed_date = excluded.changed_date, permissions = excluded.permissions,
             hash = CASE WHEN files.modified_date = excluded.modified_date
                          AND files.size = excluded.size THEN files.hash END,
             modified_date = excluded.modified_date, size = excluded.size,
             status = excluded.status, last_error = NULL",
        params![src_root, dst_root],
    )?;
    // Records of files no longer in the source, unless their absence may be a read error
    let mut removed = 0;
    if errors == 0 {
        removed = db.conn.execute(
            "DELETE FROM files WHERE substr(source_path, length(?1) + 2) NOT IN (SELECT rel FROM src)",
            [src_root],
        )?;
    }
    db.conn.execute(
        "UPDATE sync SET scan_completed_at = unixepoch(), scan_errors = ?1",
        [errors],
    )?;
    let pending: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM files WHERE status = 'pending'", [], |r| r.get(0))?;

    logger.emit(&format!(
        "PROGRESS phase=scan done=1 source_files={} dest_files={} pending={} scan_errors={} removed_records={}",
        source_files, dest_files, pending, errors, removed
    ));
    Ok(ScanOutcome { source_files, dest_files, pending: pending as u64, errors })
}

/// Walks one tree, sending its files; returns the number of entries that could not be read.
/// An entry that vanishes during the walk is absent, not an error.
fn walk(root: &PathBuf, is_source: bool, tx: mpsc::SyncSender<Entry>, logger: &Logger) -> u64 {
    let mut errors = 0;
    let mut error = |what: String| {
        errors += 1;
        let _ = logger.log(&format!("SCAN_ERROR {}", what));
    };
    let entries = WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| is_source || !is_reserved(e.path().strip_prefix(root).unwrap_or(e.path())));
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) if e.io_error().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => continue,
            Err(e) => {
                error(format!("{}", e));
                continue;
            }
        };
        if entry.file_type().is_dir() {
            continue; // directories are implied by paths
        }
        // A symlink counts as the file it points to, whose content is copied
        let metadata = match std::fs::metadata(entry.path()) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                error(format!("{:?}: {}", entry.path(), e));
                continue;
            }
        };
        // Other kinds (links to directories, devices, sockets) hold no data to copy
        if !metadata.is_file() {
            let _ = logger.log(&format!("SKIPPED path={:?} reason=\"not a regular file\"", entry.path()));
            continue;
        }
        let Some(rel) = entry.path().strip_prefix(root).ok().and_then(Path::to_str) else {
            error(format!("{:?}: name is not valid UTF-8", entry.path()));
            continue;
        };
        #[cfg(unix)]
        let mode = std::os::unix::fs::MetadataExt::mode(&metadata);
        #[cfg(not(unix))]
        let mode = 0u32;
        let entry = (
            is_source,
            rel.to_string(),
            fold(rel),
            FileTime::from_last_modification_time(&metadata).unix_seconds(),
            FileTime::from_last_access_time(&metadata).unix_seconds(),
            metadata.len(),
            mode,
        );
        if tx.send(entry).is_err() {
            break; // the database side failed; its error is reported there
        }
    }
    errors
}
