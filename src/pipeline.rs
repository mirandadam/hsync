//! Transfer phase: N jobs, each a reader and a writer joined by a queue, take pending files
//! from a shared feed. A per-file error is checked with the probe: if both roots are fine the
//! file is marked failed and the job moves on; if not, the job waits for the roots to return.
use crate::db::{Database, PendingFile};
use crate::utils::{bytes_value, format_bytes, probe, Logger};
use anyhow::{anyhow, Result};
use blake2::Blake2b512;
use clap::ValueEnum;
use crossbeam_channel::{bounded, Receiver, Sender};
use filetime::{set_file_times, FileTime};
use md5::Md5;
use sha1::Sha1;
use sha2::digest::DynDigest;
use sha2::Sha256;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::IntoRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum HashAlgorithm {
    Md5,
    Sha1,
    Sha256,
    Blake2b,
}

/// What a reader sends its writer for each file, in order: Start, Data..., then End; or Abort
/// after Start, when the reader failed on the file (it has already handled the error).
#[derive(Debug)]
pub enum Msg {
    Start { source: PathBuf, dest: PathBuf, atime: i64, mtime: i64 },
    Data(Vec<u8>),
    /// The whole file was read; carries its hash
    End(String),
    /// The reader failed on this file: discard what was written
    Abort,
}

/// Settings of the transfer phase
pub struct Transfer {
    pub source_dir: PathBuf,
    pub dest_dir: PathBuf,
    pub hash_algo: HashAlgorithm,
    pub block_size: usize,
    pub queue_capacity: usize,
    pub jobs: usize,
    pub bw_limit: Option<u64>,
    pub retry: Retry,
    pub progress_interval: Duration,
}

/// Incremental hasher for the chosen algorithm
pub fn create_hasher(algo: HashAlgorithm) -> Box<dyn DynDigest + Send> {
    match algo {
        HashAlgorithm::Md5 => Box::new(Md5::default()),
        HashAlgorithm::Sha1 => Box::new(Sha1::default()),
        HashAlgorithm::Sha256 => Box::new(Sha256::default()),
        HashAlgorithm::Blake2b => Box::new(Blake2b512::default()),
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

/// State shared by all jobs of a transfer
struct Shared<'a> {
    t: &'a Transfer,
    db: &'a Mutex<Database>,
    logger: &'a Logger,
    limiter: Option<Limiter>,
    progress: Progress,
    /// Set by the first error that ends the run; every job stops at its next step
    error: Mutex<Option<anyhow::Error>>,
    stop: AtomicBool,
    /// A file was left pending by an outage that passed: another pass over the backlog is needed
    requeue: AtomicBool,
}

impl<'a> Shared<'a> {
    fn new(t: &'a Transfer, db: &'a Mutex<Database>, logger: &'a Logger, files_total: u64, bytes_total: u64) -> Self {
        Shared {
            t,
            db,
            logger,
            limiter: t.bw_limit.map(|rate| Limiter::new(rate, t.block_size * t.jobs)),
            progress: Progress {
                files_total,
                bytes_total,
                files: AtomicU64::new(0),
                bytes: AtomicU64::new(0),
                failed: AtomicU64::new(0),
                current: Mutex::new(vec![String::new(); t.jobs]),
                start: Instant::now(),
            },
            error: Mutex::new(None),
            stop: AtomicBool::new(false),
            requeue: AtomicBool::new(false),
        }
    }

    fn abort(&self, e: anyhow::Error) {
        self.error.lock().unwrap().get_or_insert(e);
        self.stop.store(true, Ordering::SeqCst);
    }
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Handles a failed file, in the thread that met the error and before it goes on, so the
    /// probe sees the roots as they were at the error: no space and database errors end the
    /// run; otherwise the probe decides between marking the file failed and waiting for the
    /// roots to return.
    fn fail(&self, source: &Path, error: &io::Error) {
        if matches!(error.raw_os_error(), Some(libc::ENOSPC) | Some(libc::EDQUOT)) {
            return self.abort(anyhow!("No space on the destination: {}", error));
        }
        match self.probe_or_wait() {
            Ok(true) => {
                let text = error.to_string();
                if let Err(e) = self.db.lock().unwrap().mark_failed(&source.to_string_lossy(), &text) {
                    return self.abort(e);
                }
                let _ = self.logger.log(&format!("FAILED source={:?} error={:?}", source, text));
                self.progress.failed.fetch_add(1, Ordering::Relaxed);
            }
            Ok(false) => self.requeue.store(true, Ordering::SeqCst),
            Err(e) => self.abort(e),
        }
    }

    /// Ok(true): the roots are fine now. Ok(false): they failed and came back. Err: they did not
    /// come back after the configured attempts.
    fn probe_or_wait(&self) -> Result<bool> {
        probe_or_wait(&self.t.source_dir, &self.t.dest_dir, &self.t.retry, self.logger, &self.stop)
    }
}

/// How long to wait for the roots after a failed probe
#[derive(Clone, Copy)]
pub struct Retry {
    pub attempts: u32,
    pub interval: Duration,
}

/// Runs the probe; if it fails, waits and probes again up to `retry.attempts` times (2.2).
/// Ok(true): the roots are fine. Ok(false): they failed and came back, or `stop` was set
/// meanwhile. Err: they did not come back.
pub fn probe_or_wait(source: &Path, dest: &Path, retry: &Retry, logger: &Logger, stop: &AtomicBool) -> Result<bool> {
    let Err(mut why) = probe(source, dest) else {
        return Ok(true);
    };
    for attempt in 1..=retry.attempts {
        let _ = logger.log(&format!(
            "WAIT attempt={}/{} seconds={} error={:?}",
            attempt,
            retry.attempts,
            retry.interval.as_secs(),
            why
        ));
        let until = Instant::now() + retry.interval;
        while Instant::now() < until && !stop.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(200).min(retry.interval));
        }
        if stop.load(Ordering::SeqCst) {
            return Ok(false);
        }
        match probe(source, dest) {
            Ok(()) => return Ok(false),
            Err(e) => why = e,
        }
    }
    Err(anyhow!("Source or destination unavailable after {} attempts: {}", retry.attempts, why))
}

/// Bandwidth limit shared by all jobs: a token bucket holding at most `burst` bytes, so a pause
/// does not produce a burst afterwards.
struct Limiter {
    rate: f64,
    burst: f64,
    state: Mutex<(f64, Instant)>,
}

impl Limiter {
    fn new(rate: u64, burst: usize) -> Self {
        Self { rate: rate as f64, burst: burst as f64, state: Mutex::new((burst as f64, Instant::now())) }
    }
    fn take(&self, bytes: usize) {
        let wait = {
            let mut state = self.state.lock().unwrap();
            let now = Instant::now();
            let tokens = (state.0 + now.duration_since(state.1).as_secs_f64() * self.rate).min(self.burst);
            *state = (tokens - bytes as f64, now);
            if state.0 < 0.0 { -state.0 / self.rate } else { 0.0 }
        };
        if wait > 0.0 {
            thread::sleep(Duration::from_secs_f64(wait));
        }
    }
}

/// Counters for the PROGRESS lines
struct Progress {
    files_total: u64,
    bytes_total: u64,
    files: AtomicU64,
    bytes: AtomicU64,
    failed: AtomicU64,
    current: Mutex<Vec<String>>,
    start: Instant,
}

impl Progress {
    fn line(&self) -> String {
        let (files, bytes) = (self.files.load(Ordering::Relaxed), self.bytes.load(Ordering::Relaxed));
        let elapsed = self.start.elapsed().as_secs_f64().max(0.001);
        let rate = bytes as f64 / elapsed;
        let eta = if rate > 0.0 {
            format_duration(Duration::from_secs_f64(self.bytes_total.saturating_sub(bytes) as f64 / rate))
        } else {
            "?".into()
        };
        format!(
            "PROGRESS phase=transfer files={}/{} failed={} bytes={}/{} rate={}/s eta={} current={:?}",
            files,
            self.files_total,
            self.failed.load(Ordering::Relaxed),
            bytes_value(bytes),
            bytes_value(self.bytes_total),
            bytes_value(rate as u64),
            eta,
            self.current.lock().unwrap().join(" | ")
        )
    }
}

/// Transfers the pending backlog; returns the files and bytes transferred, and an error only
/// when the run had to stop (roots gone after all attempts, no space, database error). Files
/// that fail on their own are marked failed.
pub fn run_transfer(t: &Transfer, db: &Mutex<Database>, logger: &Logger) -> (u64, u64, Result<()>) {
    let (files_total, bytes_total) = match db.lock().unwrap().pending() {
        Ok(pending) => pending,
        Err(e) => return (0, 0, Err(e)),
    };
    if files_total == 0 {
        return (0, 0, Ok(()));
    }
    println!("Transferring {} files ({}) with {} job(s)...", files_total, format_bytes(bytes_total), t.jobs);
    let shared = Shared::new(t, db, logger, files_total, bytes_total);
    let done = AtomicBool::new(false);
    thread::scope(|s| {
        s.spawn(|| report_progress(&shared, &done));
        // Ends the progress thread also when a job panics, or the scope would wait for it forever
        struct Done<'a>(&'a AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _done = Done(&done);
        // A pass goes once over the pending files; another pass follows only if an outage that
        // passed left files pending
        for _ in 0..t.retry.attempts.max(1) {
            let (file_tx, file_rx) = bounded::<PendingFile>(t.jobs * 2);
            thread::scope(|pass| {
                pass.spawn(|| feed(&shared, file_tx));
                for job in 0..t.jobs {
                    let (msg_tx, msg_rx) = bounded::<Msg>(t.queue_capacity);
                    let file_rx = file_rx.clone();
                    let shared = &shared;
                    pass.spawn(move || read_files(shared, job, file_rx, msg_tx));
                    pass.spawn(move || write_files(shared, job, msg_rx));
                }
                // Only the readers hold the feed: when they stop, the feeder's send fails
                drop(file_rx);
            });
            if shared.stopped() || !shared.requeue.swap(false, Ordering::SeqCst) {
                break;
            }
        }
    });
    logger.emit(&shared.progress.line());
    let (files, bytes) = (shared.progress.files.load(Ordering::Relaxed), shared.progress.bytes.load(Ordering::Relaxed));
    match shared.error.into_inner().unwrap() {
        Some(e) => (files, bytes, Err(e)),
        None => (files, bytes, Ok(())),
    }
}

fn report_progress(shared: &Shared, done: &AtomicBool) {
    let mut last = Instant::now();
    while !done.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(200));
        if last.elapsed() >= shared.t.progress_interval {
            last = Instant::now();
            shared.logger.emit(&shared.progress.line());
        }
    }
}

/// Sends the pending files, read from the database a page at a time
fn feed(shared: &Shared, file_tx: Sender<PendingFile>) {
    let mut after = 0i64;
    while !shared.stopped() {
        let page = match shared.db.lock().unwrap().pending_page(after, 1000) {
            Ok(page) => page,
            Err(e) => return shared.abort(e),
        };
        let Some((last, _)) = page.last() else { return };
        after = *last;
        for (_, file) in page {
            if file_tx.send(file).is_err() {
                return;
            }
        }
    }
}

/// Reader of one job: reads each file it takes from the feed and sends it to its writer
fn read_files(shared: &Shared, job: usize, file_rx: Receiver<PendingFile>, msg_tx: Sender<Msg>) {
    let mut buffer = vec![0u8; shared.t.block_size];
    for pending in file_rx {
        if shared.stopped() {
            break;
        }
        let source = PathBuf::from(&pending.source_path);
        let rel = source.strip_prefix(&shared.t.source_dir).unwrap_or(&source).display().to_string();
        shared.progress.current.lock().unwrap()[job] = rel;
        let msg = match read_file(shared, &source, PathBuf::from(&pending.dest_path), &mut buffer, &msg_tx) {
            Ok(None) => continue,
            Ok(Some(hash)) => Msg::End(hash),
            Err(error) => {
                shared.fail(&source, &error);
                Msg::Abort
            }
        };
        if msg_tx.send(msg).is_err() {
            break; // the writer stopped
        }
    }
}

/// Sends Start and the Data blocks of one file; returns its hash, or None if the writer stopped
fn read_file(
    shared: &Shared,
    source: &Path,
    dest: PathBuf,
    buffer: &mut [u8],
    msg_tx: &Sender<Msg>,
) -> io::Result<Option<String>> {
    // Open first, then read metadata from the handle: no gap between the check and the open
    let mut file = File::open(source)?;
    let metadata = file.metadata()?;
    let start = Msg::Start {
        source: source.to_path_buf(),
        dest,
        atime: FileTime::from_last_access_time(&metadata).unix_seconds(),
        mtime: FileTime::from_last_modification_time(&metadata).unix_seconds(),
    };
    if msg_tx.send(start).is_err() {
        return Ok(None);
    }
    let mut hasher = create_hasher(shared.t.hash_algo);
    let mut read = 0u64;
    loop {
        let n = file.read(buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        read += n as u64;
        if msg_tx.send(Msg::Data(buffer[..n].to_vec())).is_err() {
            return Ok(None);
        }
    }
    // A file that changed size while being read is not a consistent copy
    if read != metadata.len() {
        return Err(io::Error::other(format!("size changed during read ({} -> {} bytes)", metadata.len(), read)));
    }
    Ok(Some(hex::encode(hasher.finalize())))
}

/// A file being written: the open temporary file and where it goes when complete
struct OpenFile {
    file: File,
    tmp: PathBuf,
    source: PathBuf,
    dest: PathBuf,
    atime: i64,
    mtime: i64,
    /// Bytes written, the end of the last chunk sent to the server, and the end of the one before
    written: u64,
    sent: u64,
    confirmed: u64,
}

/// Size of the chunks a writer sends to the server while it writes
const FLUSH_CHUNK: u64 = 64 * 1024 * 1024;

impl OpenFile {
    /// Writes a block. Each full chunk is sent to the server as soon as it is written, and the
    /// writer waits for the chunk before it: the data not yet on the server stays about two
    /// chunks, instead of the whole file piling up in the page cache and stalling the final
    /// fsync (and the other jobs' files behind it).
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.file.write_all(data)?;
        self.written += data.len() as u64;
        if self.written - self.sent >= FLUSH_CHUNK {
            self.sync_range(self.sent, self.written, false)?;
            self.sync_range(self.confirmed, self.sent, true)?;
            (self.confirmed, self.sent) = (self.sent, self.written);
        }
        Ok(())
    }

    /// Starts writeback of a range, and with `wait` waits until it is on the server
    #[cfg(target_os = "linux")]
    fn sync_range(&self, from: u64, to: u64, wait: bool) -> io::Result<()> {
        use libc::{SYNC_FILE_RANGE_WAIT_AFTER as AFTER, SYNC_FILE_RANGE_WAIT_BEFORE as BEFORE, SYNC_FILE_RANGE_WRITE as WRITE};
        use std::os::fd::AsRawFd;
        if to == from {
            return Ok(());
        }
        let flags = if wait { BEFORE | WRITE | AFTER } else { WRITE };
        // SAFETY: plain syscall on a file descriptor owned by `self.file`
        let r = unsafe { libc::sync_file_range(self.file.as_raw_fd(), from as i64, (to - from) as i64, flags) };
        if r != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// Elsewhere there is no sync_file_range; the final fsync flushes the whole file
    #[cfg(not(target_os = "linux"))]
    fn sync_range(&self, _from: u64, _to: u64, _wait: bool) -> io::Result<()> {
        Ok(())
    }

    fn discard(self) {
        drop(self.file);
        let _ = fs::remove_file(&self.tmp);
    }
}

/// Writer of one job: each file goes to a temporary file in the destination's `.hsync-tmp/`,
/// kept open from first to last block, and is renamed into place only after it is flushed to
/// the server and closed.
fn write_files(shared: &Shared, job: usize, msg_rx: Receiver<Msg>) {
    let tmp_dir = shared.t.dest_dir.join(crate::utils::TMP_DIR);
    let mut current: Option<OpenFile> = None;
    // After a writer error, the rest of that file's blocks are dropped until its End
    let mut discarding = false;
    let mut counter = 0u64;
    for msg in msg_rx {
        if shared.stopped() {
            break;
        }
        match msg {
            Msg::Start { source, dest, atime, mtime } => {
                counter += 1;
                let tmp = tmp_dir.join(format!("{}-{}.tmp", job, counter));
                match File::create(&tmp) {
                    Ok(file) => {
                        current = Some(OpenFile { file, tmp, source, dest, atime, mtime, written: 0, sent: 0, confirmed: 0 });
                        discarding = false;
                    }
                    Err(e) => {
                        discarding = true;
                        shared.fail(&source, &e);
                    }
                }
            }
            Msg::Data(data) => {
                if discarding {
                    continue;
                }
                let Some(open) = current.as_mut() else { continue };
                if let Some(limiter) = &shared.limiter {
                    limiter.take(data.len());
                }
                if let Err(e) = open.write(&data) {
                    let open = current.take().unwrap();
                    let source = open.source.clone();
                    open.discard();
                    discarding = true;
                    shared.fail(&source, &e);
                    continue;
                }
                shared.progress.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
            }
            Msg::End(hash) => {
                let Some(open) = current.take() else { continue };
                if discarding {
                    open.discard();
                    continue;
                }
                let (source, dest, tmp) = (open.source.clone(), open.dest.clone(), open.tmp.clone());
                if let Err(e) = finish_file(open) {
                    let _ = fs::remove_file(&tmp);
                    shared.fail(&source, &e);
                    continue;
                }
                if let Err(e) = shared.db.lock().unwrap().mark_synced(&source.to_string_lossy(), &hash) {
                    return shared.abort(e);
                }
                let _ = shared
                    .logger
                    .log(&format!("TRANSFERRED source={:?} dest={:?} hash={}", source, dest, hash));
                shared.progress.files.fetch_add(1, Ordering::Relaxed);
            }
            Msg::Abort => {
                if let Some(open) = current.take() {
                    open.discard();
                }
                discarding = false;
            }
        }
    }
    // Stopped, or the reader ended mid-file: the partial temporary file is removed
    if let Some(open) = current.take() {
        open.discard();
    }
}

/// Flushes and closes the temporary file (checking both), sets its times, then renames it into place
fn finish_file(open: OpenFile) -> io::Result<()> {
    open.file.sync_all()?;
    let fd = open.file.into_raw_fd();
    // SAFETY: fd comes from into_raw_fd and is closed exactly once here
    if unsafe { libc::close(fd) } != 0 {
        return Err(io::Error::last_os_error());
    }
    set_file_times(&open.tmp, FileTime::from_unix_time(open.atime, 0), FileTime::from_unix_time(open.mtime, 0))?;
    if let Some(parent) = open.dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&open.tmp, &open.dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;

    /// A source root holding `a.bin` (recorded as pending), a destination root with its marker
    /// and temporary directory, and an old `a.bin` already in the destination.
    struct Fixture {
        dir: tempfile::TempDir,
        t: Transfer,
        db: Mutex<Database>,
        logger: Logger,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        fs::create_dir_all(dst.join(crate::utils::TMP_DIR)).unwrap();
        fs::create_dir(&src).unwrap();
        fs::write(src.join("a.bin"), "new content").unwrap();
        fs::write(dst.join(crate::utils::MARKER), "").unwrap();
        fs::write(dst.join("a.bin"), "old").unwrap();
        let db = Database::open(":memory:").unwrap();
        db.conn
            .execute(
                "INSERT INTO files (source_path, dest_path, size, status) VALUES (?1, ?2, 11, 'pending')",
                [src.join("a.bin").to_str().unwrap(), dst.join("a.bin").to_str().unwrap()],
            )
            .unwrap();
        let t = Transfer {
            source_dir: src,
            dest_dir: dst,
            hash_algo: HashAlgorithm::Sha256,
            block_size: 4,
            queue_capacity: 4,
            jobs: 1,
            bw_limit: None,
            retry: Retry { attempts: 1, interval: Duration::ZERO },
            progress_interval: Duration::from_secs(3600),
        };
        let logger = Logger::new(dir.path().join("log").to_str().unwrap());
        Fixture { dir, t, db: Mutex::new(db), logger }
    }

    impl Fixture {
        /// Runs one writer over `msgs`; returns the destination content and the temporary files left
        fn write(&self, msgs: Vec<Msg>) -> (String, usize) {
            let shared = Shared::new(&self.t, &self.db, &self.logger, 1, 11);
            let (tx, rx) = unbounded();
            msgs.into_iter().for_each(|m| tx.send(m).unwrap());
            drop(tx);
            write_files(&shared, 0, rx);
            assert!(shared.error.lock().unwrap().is_none(), "{:?}", shared.error.lock().unwrap());
            let content = fs::read_to_string(self.t.dest_dir.join("a.bin")).unwrap();
            (content, fs::read_dir(self.t.dest_dir.join(crate::utils::TMP_DIR)).unwrap().count())
        }
        fn start(&self) -> Msg {
            Msg::Start {
                source: self.t.source_dir.join("a.bin"),
                dest: self.t.dest_dir.join("a.bin"),
                atime: 1_600_000_000,
                mtime: 1_500_000_000,
            }
        }
        fn status(&self) -> (String, Option<String>) {
            self.db
                .lock()
                .unwrap()
                .conn
                .query_row("SELECT status, last_error FROM files", [], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
        }
    }

    #[test]
    fn test_writer_never_leaves_partial_file_under_final_name() {
        let f = fixture();
        // The reader failed mid-file (it handled the error): nothing replaced, nothing left
        assert_eq!(f.write(vec![f.start(), Msg::Data(b"new ".to_vec()), Msg::Abort]), ("old".into(), 0));
        assert_eq!(f.status().0, "pending");
        // The reader stopped mid-file (channel closed): the same
        let f = fixture();
        assert_eq!(f.write(vec![f.start(), Msg::Data(b"new ".to_vec())]), ("old".into(), 0));
        assert_eq!(f.status().0, "pending");
    }

    #[test]
    fn test_writer_completes_file_with_times() {
        let f = fixture();
        let msgs = vec![f.start(), Msg::Data(b"new ".to_vec()), Msg::Data(b"content".to_vec()), Msg::End("h".into())];
        assert_eq!(f.write(msgs), ("new content".into(), 0));
        let meta = fs::metadata(f.t.dest_dir.join("a.bin")).unwrap();
        assert_eq!(FileTime::from_last_modification_time(&meta).unix_seconds(), 1_500_000_000);
        assert_eq!(f.status(), ("synced".into(), None));
    }

    #[test]
    fn test_failed_probe_marks_no_file_failed() {
        // The source root is empty, as an unmounted share looks: the error is not the file's
        let f = fixture();
        fs::remove_file(f.t.source_dir.join("a.bin")).unwrap();
        let shared = Shared::new(&f.t, &f.db, &f.logger, 1, 11);
        shared.fail(&f.t.source_dir.join("a.bin"), &io::Error::from(io::ErrorKind::NotFound));
        let err = shared.error.lock().unwrap().take().expect("run stopped").to_string();
        assert!(err.contains("is empty"), "{}", err);
        assert_eq!(f.status().0, "pending");
        assert!(fs::read_to_string(f.dir.path().join("log")).unwrap().contains("WAIT attempt=1/1"));
    }

    #[test]
    fn test_roots_that_stay_away_end_the_transfer_without_hanging() {
        // More pending files than the channels hold, and a source root that reads as empty
        let f = fixture();
        fs::remove_file(f.t.source_dir.join("a.bin")).unwrap();
        for i in 0..200 {
            let path = f.t.source_dir.join(format!("f{}", i));
            f.db.lock().unwrap().conn.execute(
                "INSERT INTO files (source_path, dest_path, size, status) VALUES (?1, ?1, 1, 'pending')",
                [path.to_str().unwrap()],
            ).unwrap();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let (_, _, result) = run_transfer(&f.t, &f.db, &f.logger);
            let failed = f.db.lock().unwrap().failed_files().unwrap().len();
            tx.send((result.map_err(|e| e.to_string()), failed)).unwrap();
        });
        let (result, failed) = rx.recv_timeout(Duration::from_secs(30)).expect("the transfer hung");
        assert!(result.unwrap_err().contains("unavailable"));
        assert_eq!(failed, 0, "an outage must not mark files failed");
    }

    #[test]
    fn test_writer_sends_each_chunk_and_waits_for_the_one_before() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("t");
        let mut open = OpenFile {
            file: File::create(&tmp).unwrap(),
            tmp: tmp.clone(),
            source: PathBuf::new(),
            dest: PathBuf::new(),
            atime: 0,
            mtime: 0,
            written: 0,
            sent: 0,
            confirmed: 0,
        };
        let block = vec![7u8; 4 * 1024 * 1024];
        for _ in 0..33 {
            open.write(&block).unwrap();
        }
        let mib = 1024 * 1024;
        assert_eq!((open.written, open.sent, open.confirmed), (132 * mib, 128 * mib, 64 * mib));
        assert_eq!(fs::metadata(&tmp).unwrap().len(), 132 * mib);
    }

    #[test]
    fn test_limiter_holds_total_rate_without_burst_after_pause() {
        let limiter = Limiter::new(1_000_000, 100_000);
        thread::sleep(Duration::from_millis(300)); // a pause must not build up credit
        let start = Instant::now();
        for _ in 0..6 {
            limiter.take(100_000);
        }
        // 600 kB at 1 MB/s, less the 100 kB burst: at least 0.5 s
        assert!(start.elapsed() >= Duration::from_millis(480), "{:?}", start.elapsed());
    }

    #[test]
    fn test_create_hasher() {
        let expected = [
            (HashAlgorithm::Md5, "5d41402abc4b2a76b9719d911017c592"),
            (HashAlgorithm::Sha1, "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d"),
            (HashAlgorithm::Sha256, "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"),
            (HashAlgorithm::Blake2b, "e4cfa39a3d37be31c59609e807970799caa68a19bfaa15135f165085e01d41a65ba1e1b146aeb6bd0092b49eac214c103ccfa3a365954bbbe52f74a2b3620c94"),
        ];
        for (algo, hash) in expected {
            let mut h = create_hasher(algo);
            h.update(b"hel");
            h.update(b"lo");
            assert_eq!(hex::encode(h.finalize()), hash, "{:?}", algo);
        }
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
