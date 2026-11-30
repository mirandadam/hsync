use anyhow::{anyhow, Result};
use chrono::Local;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

/// Directory in the destination root where files are written before being renamed into place
pub const TMP_DIR: &str = ".hsync-tmp";

/// Empty file in the destination root that shows the destination share is mounted
pub const MARKER: &str = ".hsync-dest";

/// Checks that the source root lists at least one entry and that the destination root lists and
/// holds the marker. An unmounted share is an empty, readable directory without the marker.
pub fn probe(source: &Path, dest: &Path) -> Result<(), String> {
    probe_source(source)?;
    probe_dest(dest, true)
}

pub fn probe_source(source: &Path) -> Result<(), String> {
    let mut entries = std::fs::read_dir(source).map_err(|e| format!("source root {:?}: {}", source, e))?;
    match entries.next() {
        None => Err(format!("source root {:?} is empty", source)),
        Some(Err(e)) => Err(format!("source root {:?}: {}", source, e)),
        Some(Ok(_)) => Ok(()),
    }
}

/// `with_marker` is false only before the marker exists (a dry run of a new database)
pub fn probe_dest(dest: &Path, with_marker: bool) -> Result<(), String> {
    std::fs::read_dir(dest).map_err(|e| format!("destination root {:?}: {}", dest, e))?;
    if with_marker {
        std::fs::symlink_metadata(dest.join(MARKER))
            .map_err(|e| format!("destination marker {:?}: {}", dest.join(MARKER), e))?;
    }
    Ok(())
}

/// True for the tool's own entries in the destination root, which are not destination data
pub fn is_reserved(relative: &Path) -> bool {
    relative
        .components()
        .next()
        .is_some_and(|c| c.as_os_str() == TMP_DIR || c.as_os_str() == MARKER)
}

/// Parses a human-readable bandwidth string (e.g., "20M", "512K") into bytes per second.
/// Supports suffixes: K/k (1024), M/m (1024²), G/g (1024³). No suffix means bytes.
pub fn parse_bandwidth(s: &str) -> Result<u64> {
    let s = s.trim();
    if s.is_empty() {
        return Err(anyhow!("Bandwidth value cannot be empty"));
    }

    // Check if the last character is a suffix
    let last_char = s.chars().last().unwrap();
    let (num_str, multiplier) = match last_char {
        'K' | 'k' => (&s[..s.len() - 1], 1024u64),
        'M' | 'm' => (&s[..s.len() - 1], 1024u64 * 1024),
        'G' | 'g' => (&s[..s.len() - 1], 1024u64 * 1024 * 1024),
        _ => (s, 1u64),
    };

    let num: f64 = num_str
        .trim()
        .parse()
        .map_err(|_| anyhow!("Invalid bandwidth value: '{}'", s))?;

    if num < 0.0 {
        return Err(anyhow!("Bandwidth value cannot be negative"));
    }

    let result = (num * multiplier as f64).round() as u64;
    if result == 0 && num > 0.0 {
        return Err(anyhow!("Bandwidth value too small"));
    }

    Ok(result)
}

/// Byte count as a `key=value` value, without spaces (e.g., "1.50GiB")
pub fn bytes_value(bytes: u64) -> String {
    format_bytes(bytes).replace(' ', "")
}

/// Formats byte count in human-readable form (e.g., "1.5 GiB")
pub fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    const TIB: u64 = GIB * 1024;

    if bytes >= TIB {
        format!("{:.2} TiB", bytes as f64 / TIB as f64)
    } else if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.2} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.2} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{} B", bytes)
    }
}

/// Exclusive lock on `<db>.lock` holding the PID of the run; the kernel releases it when the
/// process ends, even by a crash or kill.
pub struct RunLock {
    _file: std::fs::File,
}

impl RunLock {
    /// Takes the lock, or returns None after printing the PID of the run that holds it
    pub fn take(path: &str) -> Result<Option<Self>> {
        use std::os::fd::AsRawFd;
        let mut file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
        // SAFETY: flock on a file descriptor owned by `file`
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let pid = std::fs::read_to_string(path).unwrap_or_default();
            eprintln!("Another hsync run (PID {}) is using this database; try later", pid.trim());
            return Ok(None);
        }
        file.set_len(0)?;
        write!(file, "{}", std::process::id())?;
        Ok(Some(Self { _file: file }))
    }

    /// PID of the run holding the lock, read without taking it: the PID written in the lock
    /// file, if that process is alive and is hsync
    pub fn holder(path: &str) -> Option<u32> {
        let pid: u32 = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
        let cmdline = std::fs::read(format!("/proc/{}/cmdline", pid)).ok()?;
        String::from_utf8_lossy(&cmdline).contains("hsync").then_some(pid)
    }
}

#[derive(Clone)]
pub struct Logger {
    file_path: String,
}

impl Logger {
    pub fn new(file_path: &str) -> Self {
        Self {
            file_path: file_path.to_string(),
        }
    }

    pub fn log(&self, message: &str) -> Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file_path)?;

        let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S");
        writeln!(file, "[{}] {}", timestamp, message)?;
        Ok(())
    }

    /// Logs a line and prints it on standard output (PROGRESS, SUMMARY)
    pub fn emit(&self, message: &str) {
        println!("{}", message);
        if let Err(e) = self.log(message) {
            eprintln!("Cannot write the log: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Read;

    #[test]
    fn test_parse_bandwidth_with_suffixes() {
        // Basic suffixes
        assert_eq!(parse_bandwidth("1K").unwrap(), 1024);
        assert_eq!(parse_bandwidth("1k").unwrap(), 1024);
        assert_eq!(parse_bandwidth("1M").unwrap(), 1024 * 1024);
        assert_eq!(parse_bandwidth("1m").unwrap(), 1024 * 1024);
        assert_eq!(parse_bandwidth("1G").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_bandwidth("1g").unwrap(), 1024 * 1024 * 1024);

        // Larger values
        assert_eq!(parse_bandwidth("20M").unwrap(), 20 * 1024 * 1024);
        assert_eq!(parse_bandwidth("512K").unwrap(), 512 * 1024);

        // Raw bytes (no suffix)
        assert_eq!(parse_bandwidth("1000000").unwrap(), 1000000);
        assert_eq!(parse_bandwidth("20000000").unwrap(), 20000000);

        // Decimal values
        assert_eq!(
            parse_bandwidth("1.5M").unwrap(),
            (1.5 * 1024.0 * 1024.0) as u64
        );
        assert_eq!(
            parse_bandwidth("0.5G").unwrap(),
            (0.5 * 1024.0 * 1024.0 * 1024.0) as u64
        );

        // Whitespace handling
        assert_eq!(parse_bandwidth(" 10M ").unwrap(), 10 * 1024 * 1024);
    }

    #[test]
    fn test_parse_bandwidth_errors() {
        assert!(parse_bandwidth("").is_err());
        assert!(parse_bandwidth("abc").is_err());
        assert!(parse_bandwidth("M").is_err());
        assert!(parse_bandwidth("-10M").is_err());
    }

    #[test]
    fn test_logger() -> Result<()> {
        let log_path = "test_log.txt";
        let _ = fs::remove_file(log_path); // Ensure clean start

        let logger = Logger::new(log_path);
        logger.log("Test message 1")?;
        logger.log("Test message 2")?;

        let mut content = String::new();
        fs::File::open(log_path)?.read_to_string(&mut content)?;

        assert!(content.contains("Test message 1"));
        assert!(content.contains("Test message 2"));
        assert!(content.contains("[")); // Timestamp check

        fs::remove_file(log_path)?;
        Ok(())
    }
}

// Global logger instance could be used, or passed around.
// For simplicity in this PoC, we might just instantiate it where needed or pass it.
