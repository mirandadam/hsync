pub mod cleanup;
pub mod db;
pub mod pipeline;
pub mod scan;
pub mod utils;

use anyhow::{bail, Result};
use clap::Parser;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use db::Database;
use pipeline::{probe_or_wait, run_transfer, HashAlgorithm, Retry, Transfer};
use std::sync::atomic::AtomicBool;
use scan::run_scan;
use utils::{bytes_value, format_bytes, parse_bandwidth, Logger, RunLock, MARKER, TMP_DIR};

#[derive(Parser, Debug, Clone)]
#[command(author, version, about, long_about = None)]
pub struct Args {
    /// Path to source directory
    #[arg(long, required_unless_present = "status")]
    pub source: Option<PathBuf>,

    /// Path to destination directory
    #[arg(long, required_unless_present = "status")]
    pub dest: Option<PathBuf>,

    /// Local database file path
    #[arg(long, default_value = "hsync.db")]
    pub db: String,

    /// Audit log file path
    #[arg(long, default_value = "hsync.log")]
    pub log: String,

    /// Maximum transfer speed (e.g., 20M, 512K, 1G, or raw bytes)
    #[arg(long)]
    pub bwlimit: Option<String>,

    /// Checksum algorithm to use
    #[arg(long, value_enum, default_value_t = HashAlgorithm::Sha256)]
    pub checksum: HashAlgorithm,

    /// Enable deletion of extra files in destination
    #[arg(long)]
    pub delete_extras: bool,

    /// Maximum files cleanup may delete; above it, cleanup deletes nothing
    #[arg(long, default_value_t = 1000)]
    pub max_delete: u64,

    /// Scan and report what would be done; change nothing
    #[arg(long)]
    pub dry_run: bool,

    /// Report the state recorded in the database and exit
    #[arg(long)]
    pub status: bool,

    /// With --status, list every failed file with its error
    #[arg(long, requires = "status")]
    pub failed: bool,

    /// Force a full rescan, ignoring any existing backlog
    #[arg(long)]
    pub rescan: bool,

    /// Accept a source with fewer than half the files the database knows
    #[arg(long)]
    pub accept_source_shrink: bool,

    /// Block size for file transfer (e.g., 1M, 512K)
    #[arg(long, default_value = "5M")]
    pub block_size: String,

    /// Number of block queue slots per job
    #[arg(long, default_value_t = 20)]
    pub queue_capacity: usize,

    /// Parallel transfer jobs
    #[arg(long, default_value_t = 1)]
    pub jobs: usize,

    /// Consecutive failed probes of the roots before giving up
    #[arg(long, default_value_t = 10)]
    pub retry_attempts: u32,

    /// Seconds between probes while the roots are unavailable
    #[arg(long, default_value_t = 60)]
    pub retry_interval_seconds: u64,

    /// Seconds between PROGRESS lines
    #[arg(long, default_value_t = 60)]
    pub progress_interval_seconds: u64,
}

/// Runs hsync and returns the exit code: 0 complete, 2 finished but incomplete, 3 another run
/// holds the lock. An error means the run was aborted (exit code 1).
pub fn run(args: Args) -> Result<i32> {
    if args.status {
        return status(&args);
    }
    let Some(_lock) = RunLock::take(&format!("{}.lock", args.db))? else {
        return Ok(3);
    };
    let logger = Logger::new(&args.log);
    logger.log(&format!(
        "START version={} mode={} args={:?}",
        env!("CARGO_PKG_VERSION"),
        if args.dry_run { "dry-run" } else { "sync" },
        std::env::args().skip(1).collect::<Vec<_>>().join(" ")
    ))?;
    let mut summary = Summary::default();
    let result = sync(&args, &logger, &mut summary);
    let code = match &result {
        Ok(()) => summary.exit_code(),
        Err(e) => {
            summary.error = Some(format!("{:#}", e));
            1
        }
    };
    logger.emit(&summary.line(code));
    match code {
        0 if args.dry_run => println!("Dry run completed; nothing was changed."),
        0 => println!("Sync completed."),
        2 => println!("Sync INCOMPLETE: {}; see hsync --status --failed", summary.reasons().join(", ")),
        _ => {}
    }
    result.map(|()| code)
}

/// What the SUMMARY line reports
#[derive(Default)]
struct Summary {
    scan_completed_at: Option<i64>,
    files_transferred: u64,
    bytes_transferred: u64,
    pending: u64,
    failed: u64,
    scan_errors: u64,
    deleted: u64,
    cleanup: &'static str,
    cleanup_reason: String,
    error: Option<String>,
}

impl Summary {
    fn exit_code(&self) -> i32 {
        if self.reasons().is_empty() { 0 } else { 2 }
    }
    fn reasons(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        if self.pending > 0 {
            reasons.push(format!("{} pending", self.pending));
        }
        if self.failed > 0 {
            reasons.push(format!("{} failed", self.failed));
        }
        if self.scan_errors > 0 {
            reasons.push(format!("{} scan errors", self.scan_errors));
        }
        if self.cleanup == "refused" {
            reasons.push(format!("cleanup refused: {}", self.cleanup_reason));
        }
        reasons
    }
    fn line(&self, code: i32) -> String {
        let mut line = format!(
            "SUMMARY scan_completed_at={} transferred={} bytes={} pending={} failed={} scan_errors={} deleted={} cleanup={} exit={}",
            self.scan_completed_at.map_or("none".into(), format_time),
            self.files_transferred,
            bytes_value(self.bytes_transferred),
            self.pending,
            self.failed,
            self.scan_errors,
            self.deleted,
            if self.cleanup.is_empty() { "off" } else { self.cleanup },
            code
        );
        if !self.cleanup_reason.is_empty() {
            line += &format!(" cleanup_reason={:?}", self.cleanup_reason);
        }
        if let Some(e) = &self.error {
            line += &format!(" error={:?}", e);
        }
        line
    }
}

fn sync(args: &Args, logger: &Logger, summary: &mut Summary) -> Result<()> {
    // Roots are stored in the database and prefixed to every path: absolute, no trailing slash
    let source: PathBuf = std::path::absolute(args.source.as_ref().unwrap())?.components().collect();
    let dest: PathBuf = std::path::absolute(args.dest.as_ref().unwrap())?.components().collect();
    let bw_limit = args.bwlimit.as_deref().map(parse_bandwidth).transpose()?;
    let block_size = parse_bandwidth(&args.block_size)? as usize;
    if bw_limit == Some(0) || block_size == 0 || args.jobs == 0 {
        bail!("--bwlimit, --block-size and --jobs must be greater than zero");
    }
    if !dest.is_dir() {
        bail!("Destination root {:?} does not exist", dest);
    }
    let progress_interval = Duration::from_secs(args.progress_interval_seconds);
    let retry = Retry { attempts: args.retry_attempts, interval: Duration::from_secs(args.retry_interval_seconds) };

    // A dry run does everything inside one transaction, rolled back at the end, and does not
    // create a database that does not exist
    let db = match args.dry_run {
        true if !Path::new(&args.db).exists() => Database::connect(":memory:")?,
        _ => Database::connect(&args.db)?,
    };
    if args.dry_run {
        db.conn.execute_batch("BEGIN IMMEDIATE")?;
    }
    let marker = dest.join(MARKER);
    let first_run = db.check_roots(path_str(&source)?, path_str(&dest)?)?;
    if !args.dry_run {
        db.use_wal()?;
    }
    if first_run {
        if !args.dry_run {
            fs::write(&marker, "")?; // first run of this database
        }
    } else if !marker.exists() {
        bail!("Destination marker {:?} is missing: destination unmounted or wrong", marker);
    }

    let pending = db.pending()?.0;
    let scanned = args.dry_run || args.rescan || pending == 0;
    if scanned {
        if !args.dry_run {
            db.conn.execute_batch("BEGIN IMMEDIATE")?;
        }
        let outcome = run_scan(&source, &dest, &db, logger, args.accept_source_shrink, progress_interval, !first_run || !args.dry_run);
        if outcome.is_err() || args.dry_run {
            let result = dry_run_report(&db, logger, args, outcome.as_ref().ok().map(|o| o.errors));
            db.conn.execute_batch("ROLLBACK")?;
            outcome?;
            return result;
        }
        db.conn.execute_batch("COMMIT")?;
    } else {
        println!("Resuming: {} files pending transfer.", pending);
    }

    // The destination may have gone during a long scan: confirm the roots before writing
    // anything (the temporary directory would land in an empty mountpoint)
    probe_or_wait(&source, &dest, &retry, logger, &AtomicBool::new(false))?;

    // Temporary files left by an interrupted run are partial copies; start from an empty directory
    let tmp_dir = dest.join(TMP_DIR);
    if tmp_dir.exists() {
        let leftover = fs::read_dir(&tmp_dir)?.count();
        fs::remove_dir_all(&tmp_dir)?;
        if leftover > 0 {
            logger.log(&format!("Removed {} leftover temporary files", leftover))?;
        }
    }
    fs::create_dir(&tmp_dir)?;

    let transfer = Transfer {
        source_dir: source.clone(),
        dest_dir: dest.clone(),
        hash_algo: args.checksum,
        block_size,
        queue_capacity: args.queue_capacity,
        jobs: args.jobs,
        bw_limit,
        retry,
        progress_interval,
    };
    let db = Mutex::new(db);
    let (files, bytes, transferred) = run_transfer(&transfer, &db, logger);
    (summary.files_transferred, summary.bytes_transferred) = (files, bytes);
    let db = db.into_inner().unwrap();
    record_counts(&db, summary)?;
    transferred?;

    if args.delete_extras {
        if !scanned {
            summary.cleanup = "skipped_no_scan";
        } else if summary.scan_errors > 0 {
            summary.cleanup = "refused";
            summary.cleanup_reason = "the scan had errors".into();
        } else {
            let candidates = cleanup::candidates(&db)?;
            if let Some(reason) = cleanup::refusal(&candidates, args.max_delete) {
                summary.cleanup = "refused";
                summary.cleanup_reason = reason;
            } else {
                summary.deleted = cleanup::delete(&source, &dest, &candidates, logger, &retry, progress_interval)?;
                summary.cleanup = "done";
            }
        }
    }
    Ok(())
}

/// Reports what a dry run found (the scan's transaction is still open): files to transfer and,
/// with --delete-extras, each file cleanup would delete.
fn dry_run_report(db: &Database, logger: &Logger, args: &Args, scan_errors: Option<u64>) -> Result<()> {
    if scan_errors.is_none() {
        return Ok(()); // the scan failed; its error is reported
    }
    let (files, bytes) = db.pending()?;
    println!("Would transfer {} files ({})", files, format_bytes(bytes));
    if args.delete_extras {
        let candidates = cleanup::candidates(db)?;
        for c in &candidates {
            logger.log(&format!("WOULD_DELETE path={:?} size={}", c.rel, c.size))?;
        }
        println!("Would delete {} files (listed as WOULD_DELETE in the log)", candidates.len());
        if scan_errors.unwrap() > 0 {
            println!("Cleanup would be refused: the scan had errors");
        } else if let Some(reason) = cleanup::refusal(&candidates, args.max_delete) {
            println!("Cleanup would be refused: {}", reason);
        }
    }
    Ok(())
}

fn record_counts(db: &Database, summary: &mut Summary) -> Result<()> {
    for (status, files, _) in db.counts()? {
        match status.as_str() {
            "pending" => summary.pending = files,
            "failed" => summary.failed = files,
            _ => {}
        }
    }
    if let Some(info) = db.sync_info()? {
        summary.scan_completed_at = info.scan_completed_at;
        summary.scan_errors = info.scan_errors as u64;
    }
    Ok(())
}

/// --status: prints the database's state as key=value lines, without writing to it
fn status(args: &Args) -> Result<i32> {
    if !Path::new(&args.db).exists() {
        bail!("Database {:?} does not exist", args.db);
    }
    let db = Database::open_read_only(&args.db)?;
    if let Some(info) = db.sync_info()? {
        println!("source_root={}", info.source_root);
        println!("dest_root={}", info.dest_root);
        println!("last_scan={}", info.scan_completed_at.map_or("none".into(), format_time));
        println!("scan_errors={}", info.scan_errors);
    } else {
        println!("schema=earlier version (no roots or scan recorded)");
    }
    for (status, files, bytes) in db.counts()? {
        println!("files_{}={} bytes_{}={}", status, files, status, bytes_value(bytes));
    }
    match RunLock::holder(&format!("{}.lock", args.db)) {
        Some(pid) => println!("running_pid={}", pid),
        None => println!("running_pid=none"),
    }
    if args.failed {
        for (path, error) in db.failed_files()? {
            println!("failed={:?} error={:?}", path, error.unwrap_or_default());
        }
    }
    Ok(0)
}

fn format_time(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%dT%H:%M:%S").to_string())
        .unwrap_or_default()
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| anyhow::anyhow!("Path is not valid UTF-8: {:?}", path))
}
