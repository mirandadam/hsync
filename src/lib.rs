pub mod cleanup;
pub mod db;
pub mod pipeline;
pub mod scan;
pub mod utils;

use anyhow::{bail, Result};
use clap::Parser;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use cleanup::run_cleanup;
use db::Database;
use pipeline::{run_transfer, HashAlgorithm, Retry, Transfer};
use scan::run_scan;
use utils::{parse_bandwidth, Logger, MARKER, TMP_DIR};

#[derive(Parser, Debug, Clone)]
#[command(author, version, about, long_about = None)]
pub struct Args {
    /// Path to source directory
    #[arg(long)]
    pub source: PathBuf,

    /// Path to destination directory
    #[arg(long)]
    pub dest: PathBuf,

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

pub fn run(mut args: Args) -> Result<()> {
    // Roots are stored in the database and prefixed to every path: absolute, no trailing slash
    args.source = std::path::absolute(&args.source)?.components().collect();
    args.dest = std::path::absolute(&args.dest)?.components().collect();
    let bw_limit = args.bwlimit.as_deref().map(parse_bandwidth).transpose()?;
    let block_size = parse_bandwidth(&args.block_size)? as usize;
    if bw_limit == Some(0) || block_size == 0 || args.jobs == 0 {
        bail!("--bwlimit, --block-size and --jobs must be greater than zero");
    }
    if !args.dest.is_dir() {
        bail!("Destination root {:?} does not exist", args.dest);
    }

    let db = Database::open(&args.db)?;
    let marker = args.dest.join(MARKER);
    if db.check_roots(path_str(&args.source)?, path_str(&args.dest)?)? {
        fs::write(&marker, "")?; // first run of this database
    } else if !marker.exists() {
        bail!("Destination marker {:?} is missing: destination unmounted or wrong", marker);
    }
    let db = Mutex::new(db);
    let logger = Logger::new(&args.log);

    // Source scan errors of this run; None when no scan ran (cleanup needs a clean scan)
    let mut scan_errors: Option<u64> = None;
    let pending = db.lock().unwrap().pending()?.0;
    if args.rescan || pending == 0 {
        println!("Scanning source and destination directories...");
        let db_guard = db.lock().unwrap();
        let outcome = run_scan(&args.source, &args.dest, &db_guard, &logger, args.accept_source_shrink)?;
        db_guard.conn.execute_batch("COMMIT")?;
        scan_errors = Some(outcome.errors);
    } else {
        println!("Resuming: {} files pending transfer.", pending);
    }

    // Temporary files left by an interrupted run are partial copies; start from an empty directory
    let tmp_dir = args.dest.join(TMP_DIR);
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir)?;

    let transfer = Transfer {
        source_dir: args.source.clone(),
        dest_dir: args.dest.clone(),
        hash_algo: args.checksum,
        block_size,
        queue_capacity: args.queue_capacity,
        jobs: args.jobs,
        bw_limit,
        retry: Retry { attempts: args.retry_attempts, interval: Duration::from_secs(args.retry_interval_seconds) },
        progress_interval: Duration::from_secs(args.progress_interval_seconds),
    };
    run_transfer(&transfer, &db, &logger)?;

    if args.delete_extras {
        run_cleanup(&args.source, &args.dest, &logger, scan_errors)?;
    }
    println!("Sync completed.");
    Ok(())
}

fn path_str(path: &std::path::Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| anyhow::anyhow!("Path is not valid UTF-8: {:?}", path))
}
