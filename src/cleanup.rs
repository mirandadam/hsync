//! Cleanup (--delete-extras): deletes destination files with no source file, as found by the
//! scan of this run, after checking each one again.
use crate::db::Database;
use crate::pipeline::{probe_or_wait, Retry};
use crate::utils::{format_bytes, Logger};
use anyhow::{anyhow, Result};
use filetime::FileTime;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// A destination file with no source file: relative path, size and mtime seen by the scan
pub struct Candidate {
    pub rel: String,
    pub size: u64,
    pub mtime: i64,
}

/// Destination files of the last scan (temporary tables) with no source file at the same
/// relative path, compared ignoring case (see `scan::fold`), because on SMB a destination
/// `a.txt` is the same file as a source `A.txt`
pub fn candidates(db: &Database) -> Result<Vec<Candidate>> {
    let mut stmt = db.conn.prepare(
        "SELECT rel, size, mtime FROM dst d
         WHERE NOT EXISTS (SELECT 1 FROM src s WHERE s.fold = d.fold)
         ORDER BY rel",
    )?;
    let rows = stmt.query_map([], |r| Ok(Candidate { rel: r.get(0)?, size: r.get(1)?, mtime: r.get(2)? }))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The reason cleanup must be refused, if any: more candidates than --max-delete
pub fn refusal(candidates: &[Candidate], max_delete: u64) -> Option<String> {
    let bytes: u64 = candidates.iter().map(|c| c.size).sum();
    (candidates.len() as u64 > max_delete).then(|| {
        format!(
            "{} files ({}) to delete exceed --max-delete {}",
            candidates.len(),
            format_bytes(bytes),
            max_delete
        )
    })
}

/// Deletes the candidates; returns how many were deleted. Each deletion is preceded by the probe
/// (waiting for the roots as the transfer does; cleanup stops with an error if they do not
/// return), a source check where only "not found" confirms absence, and a check that the
/// destination file still has the size and mtime of the scan.
pub fn delete(
    source: &Path,
    dest: &Path,
    candidates: &[Candidate],
    logger: &Logger,
    retry: &Retry,
    progress_interval: Duration,
) -> Result<u64> {
    let mut deleted = 0;
    let mut last_progress = Instant::now();
    for (i, c) in candidates.iter().enumerate() {
        if last_progress.elapsed() >= progress_interval {
            last_progress = Instant::now();
            logger.emit(&format!("PROGRESS phase=cleanup checked={}/{} deleted={}", i, candidates.len(), deleted));
        }
        probe_or_wait(source, dest, retry, logger, &AtomicBool::new(false))
            .map_err(|e| anyhow!("Cleanup stopped: {}", e))?;
        match fs::symlink_metadata(source.join(&c.rel)) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Ok(_) => continue, // appeared in the source since the scan
            Err(e) => {
                logger.log(&format!("KEPT path={:?} error={:?}", c.rel, e.to_string()))?;
                continue;
            }
        }
        let path = dest.join(&c.rel);
        match fs::symlink_metadata(&path) {
            Ok(m) if m.len() == c.size && FileTime::from_last_modification_time(&m).unix_seconds() == c.mtime => {}
            _ => continue, // changed or gone since the scan
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                logger.log(&format!("DELETED path={:?} size={}", path, c.size))?;
                deleted += 1;
            }
            Err(e) => logger.log(&format!("KEPT path={:?} error={:?}", path, e.to_string()))?,
        }
    }
    Ok(deleted)
}
