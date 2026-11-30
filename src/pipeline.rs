use crate::db::Database;
use crate::utils::{format_bytes, Logger};
use anyhow::{Context, Result};
use blake2::{Blake2b512, Digest as Blake2Digest};
use clap::ValueEnum;
use crossbeam_channel::{Receiver, Sender};
use filetime::{set_file_times, FileTime};
use indicatif::{ProgressBar, ProgressState, ProgressStyle};
use md5::Md5;
use sha1::Sha1;
use sha2::Sha256;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::IntoRawFd;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum HashAlgorithm {
    Md5,
    Sha1,
    Sha256,
    Blake2b,
}

/// What the reader sends the writer for each file, in order: Start, Data..., then End or Abort.
#[derive(Debug)]
pub enum Msg {
    Start { source: PathBuf, dest: PathBuf, atime: i64, mtime: i64 },
    Data(Vec<u8>),
    /// The whole file was read; carries its hash
    End(String),
    /// The reader failed; the writer discards the file
    Abort,
}

#[derive(Clone)]
pub struct PipelineConfig {
    pub source_dir: PathBuf,
    pub dest_dir: PathBuf,
    pub bw_limit: Option<u64>, // bytes per second
    #[allow(dead_code)]
    pub db_path: String,
    #[allow(dead_code)]
    pub log_path: String,
    pub hash_algo: HashAlgorithm,
    pub block_size: usize,
}

trait DynDigest: Send {
    fn update(&mut self, data: &[u8]);
    fn finalize_hex(&self) -> String;
}

struct Md5Wrapper(Md5);
impl DynDigest for Md5Wrapper {
    fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }
    fn finalize_hex(&self) -> String {
        hex::encode(self.0.clone().finalize())
    }
}

struct Sha1Wrapper(Sha1);
impl DynDigest for Sha1Wrapper {
    fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }
    fn finalize_hex(&self) -> String {
        hex::encode(self.0.clone().finalize())
    }
}

struct Sha256Wrapper(Sha256);
impl DynDigest for Sha256Wrapper {
    fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }
    fn finalize_hex(&self) -> String {
        hex::encode(self.0.clone().finalize())
    }
}

struct Blake2bWrapper(Blake2b512);
impl DynDigest for Blake2bWrapper {
    fn update(&mut self, data: &[u8]) {
        Blake2Digest::update(&mut self.0, data);
    }
    fn finalize_hex(&self) -> String {
        hex::encode(self.0.clone().finalize())
    }
}

fn create_hasher(algo: HashAlgorithm) -> Box<dyn DynDigest> {
    match algo {
        HashAlgorithm::Md5 => Box::new(Md5Wrapper(Md5::new())),
        HashAlgorithm::Sha1 => Box::new(Sha1Wrapper(Sha1::new())),
        HashAlgorithm::Sha256 => Box::new(Sha256Wrapper(Sha256::new())),
        HashAlgorithm::Blake2b => Box::new(Blake2bWrapper(Blake2b512::new())),
    }
}

/// Formats a duration as human-readable time (e.g., "1d 2h 10m", "2h 15m")
fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs >= 86400 {
        let days = secs / 86400;
        let hours = (secs % 86400) / 3600;
        let mins = (secs % 3600) / 60;
        format!("{}d {}h {:02}m", days, hours, mins)
    } else if secs >= 3600 {
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;
        format!("{}h {:02}m", hours, mins)
    } else if secs >= 60 {
        let mins = secs / 60;
        let secs_rem = secs % 60;
        format!("{}m {:02}s", mins, secs_rem)
    } else {
        format!("{}s", secs)
    }
}

/// Producer that reads files from the database backlog (pending files).
pub fn run_producer(
    config: PipelineConfig,
    sender: Sender<Msg>,
    db: std::sync::Arc<std::sync::Mutex<Database>>,
    logger: std::sync::Arc<Logger>,
) -> Result<()> {
    let mut total_bytes_sent = 0u64;
    let transfer_start = Instant::now();

    let (pending_files, total_pending_bytes) = {
        let db_guard = db.lock().unwrap();
        (
            db_guard.get_pending_files()?,
            db_guard.pending_total_bytes()?,
        )
    };

    let total_files = pending_files.len();
    if total_files == 0 {
        println!("No files to transfer.");
        return Ok(());
    }

    println!(
        "Transferring {} files ({})...",
        total_files,
        format_bytes(total_pending_bytes)
    );

    // Per-file progress bar for ETA and bandwidth display
    let pb = ProgressBar::new(0);
    pb.set_style(
        ProgressStyle::default_bar()
            .with_key(
                "eta_formatted",
                |state: &ProgressState, w: &mut dyn std::fmt::Write| {
                    write!(w, "{}", format_duration(state.eta())).unwrap()
                },
            )
            .template("{spinner:.green} {msg}\n[{bar:40.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, ETA: {eta_formatted})")?
            .progress_chars("=>-"),
    );
    let message = |index: usize, sent: u64, path: &std::path::Path| {
        let elapsed = transfer_start.elapsed().as_secs_f64();
        let eta = if sent > 0 && elapsed > 0.0 {
            let rate = sent as f64 / elapsed;
            let remaining = total_pending_bytes.saturating_sub(sent);
            format!(" Backlog ETA: {}", format_duration(Duration::from_secs_f64(remaining as f64 / rate)))
        } else {
            String::new()
        };
        format!("[{}/{} Total: {}{}] {}", index, total_files, format_bytes(sent), eta, path.display())
    };

    let mut buffer = vec![0u8; config.block_size];
    for (index, file_record) in pending_files.into_iter().enumerate() {
        let source = PathBuf::from(&file_record.source_path);
        let relative_path = source.strip_prefix(&config.source_dir).unwrap_or(&source).to_path_buf();

        // Open first, then read metadata from the handle: no gap between the check and the open
        let mut file = match File::open(&source) {
            Ok(f) => f,
            Err(e) => {
                let reason = if e.kind() == std::io::ErrorKind::NotFound {
                    "source file no longer exists".to_string()
                } else {
                    format!("open error - {}", e)
                };
                let _ = logger.log(&format!("Skipping ({}): {:?}", reason, source));
                continue;
            }
        };
        let metadata = file.metadata()?;
        let size = metadata.len();

        pb.set_length(size);
        pb.set_position(0);
        pb.set_message(message(index + 1, total_bytes_sent, &relative_path));

        sender
            .send(Msg::Start {
                source: source.clone(),
                dest: PathBuf::from(&file_record.dest_path),
                atime: FileTime::from_last_access_time(&metadata).unix_seconds(),
                mtime: FileTime::from_last_modification_time(&metadata).unix_seconds(),
            })
            .context("Failed to send block")?;

        let mut hasher = create_hasher(config.hash_algo);
        let mut file_bytes_sent = 0u64;
        loop {
            let bytes_read = match file.read(&mut buffer) {
                Ok(n) => n,
                Err(e) => {
                    let _ = sender.send(Msg::Abort);
                    return Err(e).with_context(|| format!("Read error: {:?}", source));
                }
            };
            if bytes_read == 0 {
                break;
            }
            hasher.update(&buffer[..bytes_read]);
            // Send may block on backpressure from the bandwidth-limited writer
            sender
                .send(Msg::Data(buffer[..bytes_read].to_vec()))
                .context("Failed to send block")?;
            file_bytes_sent += bytes_read as u64;
            total_bytes_sent += bytes_read as u64;
            pb.set_position(file_bytes_sent);
            pb.set_message(message(index + 1, total_bytes_sent, &relative_path));
        }

        // A file that changed size while being read is not a consistent copy
        if file_bytes_sent != size {
            sender.send(Msg::Abort).context("Failed to send block")?;
            let _ = logger.log(&format!(
                "Skipping (size changed during read, {} -> {} bytes): {:?}",
                size, file_bytes_sent, source
            ));
            continue;
        }
        sender
            .send(Msg::End(hasher.finalize_hex()))
            .context("Failed to send block")?;
    }

    pb.finish_with_message(format!("Finished. {}", format_bytes(total_bytes_sent)));
    Ok(())
}

/// A file being written: the open temporary file and where it goes when complete.
struct OpenFile {
    file: File,
    tmp: PathBuf,
    source: PathBuf,
    dest: PathBuf,
    atime: i64,
    mtime: i64,
}

/// Writer: each file goes to a temporary file in `tmp_dir`, kept open from first to last block,
/// and is renamed to its destination only after it is flushed to the server and closed.
pub fn run_consumer(
    receiver: Receiver<Msg>,
    tmp_dir: PathBuf,
    db: std::sync::Arc<std::sync::Mutex<Database>>,
    logger: std::sync::Arc<Logger>,
    bw_limit: Option<u64>,
) -> Result<()> {
    let start_time = Instant::now();
    let mut total_bytes_written = 0u64;
    let mut current: Option<OpenFile> = None;
    let mut counter = 0u64;

    let result = (|| -> Result<()> {
        while let Ok(msg) = receiver.recv() {
            match msg {
                Msg::Start { source, dest, atime, mtime } => {
                    counter += 1;
                    let tmp = tmp_dir.join(format!("{}.tmp", counter));
                    let file = File::create(&tmp).with_context(|| format!("Create {:?}", tmp))?;
                    current = Some(OpenFile { file, tmp, source, dest, atime, mtime });
                }
                Msg::Data(data) => {
                    let open = current.as_mut().context("Data block without a file")?;
                    open.file.write_all(&data).with_context(|| format!("Write {:?}", open.tmp))?;
                    // Rate limiting on the write side to enable full-duplex streaming
                    total_bytes_written += data.len() as u64;
                    if let Some(limit) = bw_limit {
                        let expected = Duration::from_secs_f64(total_bytes_written as f64 / limit as f64);
                        let elapsed = start_time.elapsed();
                        if expected > elapsed {
                            thread::sleep(expected - elapsed);
                        }
                    }
                }
                Msg::End(hash) => {
                    let open = current.take().context("End without a file")?;
                    let (tmp, source, dest) = (open.tmp.clone(), open.source.clone(), open.dest.clone());
                    if let Err(e) = finish_file(open) {
                        let _ = fs::remove_file(&tmp);
                        return Err(e.context(format!("Finishing {:?}", dest)));
                    }
                    db.lock().unwrap().mark_synced(source.to_str().unwrap(), &hash)?;
                    logger.log(&format!("Transferred: {:?} -> {:?} (Hash: {})", source, dest, hash))?;
                }
                Msg::Abort => {
                    if let Some(open) = current.take() {
                        drop(open.file);
                        let _ = fs::remove_file(&open.tmp);
                    }
                }
            }
        }
        Ok(())
    })();

    // On error, or if the reader stopped mid-file, the partial temporary file is removed
    if let Some(open) = current.take() {
        drop(open.file);
        let _ = fs::remove_file(&open.tmp);
    }
    result
}

/// Flushes and closes the temporary file (checking both), sets its times, then renames it into place.
fn finish_file(open: OpenFile) -> Result<()> {
    open.file.sync_all().context("fsync")?;
    let fd = open.file.into_raw_fd();
    // SAFETY: fd comes from into_raw_fd and is closed exactly once here
    if unsafe { libc::close(fd) } != 0 {
        return Err(std::io::Error::last_os_error()).context("close");
    }
    set_file_times(
        &open.tmp,
        FileTime::from_unix_time(open.atime, 0),
        FileTime::from_unix_time(open.mtime, 0),
    )
    .context("set times")?;
    if let Some(parent) = open.dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&open.tmp, &open.dest).context("rename")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;
    use std::sync::{Arc, Mutex};

    fn start(dir_hint: &str) -> Msg {
        Msg::Start { source: PathBuf::from("/src/out.bin"), dest: PathBuf::from(dir_hint), atime: 1_600_000_000, mtime: 1_500_000_000 }
    }

    #[test]
    fn test_writer_never_leaves_partial_file_under_final_name() {
        for (case, tail) in [("abort", Some(Msg::Abort)), ("reader stopped mid-file", None)] {
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("out.bin");
            fs::write(&dest, "old").unwrap();
            let tmp_dir = dir.path().join("tmp");
            fs::create_dir(&tmp_dir).unwrap();
            let (tx, rx) = unbounded();
            tx.send(start(dest.to_str().unwrap())).unwrap();
            tx.send(Msg::Data(b"new partial".to_vec())).unwrap();
            if let Some(m) = tail {
                tx.send(m).unwrap();
            }
            drop(tx);
            let db = Arc::new(Mutex::new(Database::new(":memory:").unwrap()));
            let logger = Arc::new(Logger::new(dir.path().join("log").to_str().unwrap()));
            run_consumer(rx, tmp_dir.clone(), db, logger, None).unwrap();
            assert_eq!(fs::read_to_string(&dest).unwrap(), "old", "{}: previous file replaced", case);
            assert_eq!(fs::read_dir(&tmp_dir).unwrap().count(), 0, "{}: temporary file left", case);
        }
    }

    #[test]
    fn test_writer_completes_file_with_times() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("sub").join("out.bin");
        let tmp_dir = dir.path().join("tmp");
        fs::create_dir(&tmp_dir).unwrap();
        let (tx, rx) = unbounded();
        tx.send(start(dest.to_str().unwrap())).unwrap();
        tx.send(Msg::Data(b"first ".to_vec())).unwrap();
        tx.send(Msg::Data(b"second".to_vec())).unwrap();
        tx.send(Msg::End("hash".into())).unwrap();
        drop(tx);
        let db = Arc::new(Mutex::new(Database::new(":memory:").unwrap()));
        let logger = Arc::new(Logger::new(dir.path().join("log").to_str().unwrap()));
        run_consumer(rx, tmp_dir.clone(), db, logger, None).unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "first second");
        let meta = fs::metadata(&dest).unwrap();
        assert_eq!(FileTime::from_last_modification_time(&meta).unix_seconds(), 1_500_000_000);
        assert_eq!(fs::read_dir(&tmp_dir).unwrap().count(), 0);
    }

    #[test]
    fn test_create_hasher() {
        let mut h = create_hasher(HashAlgorithm::Md5);
        h.update(b"hello");
        assert_eq!(h.finalize_hex(), "5d41402abc4b2a76b9719d911017c592");

        let mut h = create_hasher(HashAlgorithm::Sha1);
        h.update(b"hello");
        assert_eq!(h.finalize_hex(), "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d");

        let mut h = create_hasher(HashAlgorithm::Sha256);
        h.update(b"hello");
        assert_eq!(
            h.finalize_hex(),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );

        let mut h = create_hasher(HashAlgorithm::Blake2b);
        h.update(b"hello");
        assert_eq!(
            h.finalize_hex(),
            "e4cfa39a3d37be31c59609e807970799caa68a19bfaa15135f165085e01d41a65ba1e1b146aeb6bd0092b49eac214c103ccfa3a365954bbbe52f74a2b3620c94"
        );
    }

    #[test]
    fn test_format_duration() {
        assert_eq!(format_duration(Duration::from_secs(30)), "30s");
        assert_eq!(format_duration(Duration::from_secs(65)), "1m 05s");
        assert_eq!(format_duration(Duration::from_secs(3600)), "1h 00m");
        assert_eq!(format_duration(Duration::from_secs(3665)), "1h 01m");
        assert_eq!(
            format_duration(Duration::from_secs(86400 + 7200 + 600)),
            "1d 2h 10m"
        );
        assert_eq!(
            format_duration(Duration::from_secs(3 * 86400 + 37 * 60)),
            "3d 0h 37m"
        );
    }
}
