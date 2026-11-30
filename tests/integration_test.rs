use anyhow::Result;
use clap::Parser;
use filetime::{set_file_mtime, FileTime};
use hsync::db::Database;
use hsync::{run, Args};
use std::fs;
use std::path::{Path, PathBuf};

/// A source and a destination tree, with the database and log beside them, in a temporary directory
struct Env {
    _dir: tempfile::TempDir,
    src: PathBuf,
    dst: PathBuf,
    db: PathBuf,
    log: PathBuf,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    Env { db: dir.path().join("hsync.db"), log: dir.path().join("hsync.log"), src, dst, _dir: dir }
}

impl Env {
    fn args(&self, extra: &[&str]) -> Args {
        let base = ["hsync", "--source", self.src.to_str().unwrap(), "--dest", self.dst.to_str().unwrap(),
            "--db", self.db.to_str().unwrap(), "--log", self.log.to_str().unwrap()];
        Args::parse_from(base.iter().chain(extra))
    }
    /// Runs hsync; Ok holds the exit code, Err means the run was aborted (exit code 1)
    fn run(&self, extra: &[&str]) -> Result<i32> {
        run(self.args(extra))
    }
    fn db(&self) -> Database {
        Database::open(&self.db).unwrap()
    }
    fn hash(&self, rel: &str) -> Option<String> {
        self.db().get_file_hash(self.src.join(rel).to_str().unwrap()).unwrap()
    }
}

/// Writes a file with the given content and modification time
fn put(path: &Path, content: &str, mtime: i64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    set_file_mtime(path, FileTime::from_unix_time(mtime, 0)).unwrap();
}

fn mtime(path: &Path) -> i64 {
    FileTime::from_last_modification_time(&fs::metadata(path).unwrap()).unix_seconds()
}

#[test]
fn test_sync_copies_files_and_rescans_changes() -> Result<()> {
    let e = env();
    put(&e.src.join("a.txt"), "alpha", 1_600_000_000);
    put(&e.src.join("sub/b.bin"), &"b".repeat(3 * 1024 * 1024), 1_600_000_100);
    put(&e.src.join("empty.txt"), "", 1_600_000_200);

    assert_eq!(e.run(&["--block-size", "1M"])?, 0);
    assert_eq!(fs::read_to_string(e.dst.join("a.txt"))?, "alpha");
    assert_eq!(fs::read(e.dst.join("sub/b.bin"))?, fs::read(e.src.join("sub/b.bin"))?);
    assert_eq!(fs::read(e.dst.join("empty.txt"))?.len(), 0);
    assert_eq!(mtime(&e.dst.join("sub/b.bin")), 1_600_000_100);
    let hash_b = e.hash("sub/b.bin").expect("hash stored");
    assert!(fs::read_to_string(&e.log)?.contains("TRANSFERRED"));

    // Changed content and mtime, a size change with the same mtime, a new file
    put(&e.src.join("a.txt"), "alpha 2", 1_600_000_300);
    put(&e.src.join("empty.txt"), "now longer", 1_600_000_200);
    put(&e.src.join("new.txt"), "new", 1_600_000_400);
    e.run(&[])?;
    assert_eq!(fs::read_to_string(e.dst.join("a.txt"))?, "alpha 2");
    assert_eq!(fs::read_to_string(e.dst.join("empty.txt"))?, "now longer");
    assert_eq!(fs::read_to_string(e.dst.join("new.txt"))?, "new");
    // An unchanged file keeps its hash through the rescan
    assert_eq!(e.hash("sub/b.bin"), Some(hash_b));
    assert_eq!(e.db().pending()?.0, 0);
    Ok(())
}

#[test]
fn test_rescan_removes_records_of_deleted_source_files() -> Result<()> {
    let e = env();
    for name in ["a", "b", "c"] {
        put(&e.src.join(name), name, 1_600_000_000);
    }
    e.run(&[])?;
    fs::remove_file(e.src.join("c"))?;
    e.run(&["--rescan"])?;
    let paths: Vec<String> = e
        .db()
        .conn
        .prepare("SELECT source_path FROM files ORDER BY 1")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(paths, vec![e.src.join("a").to_str().unwrap(), e.src.join("b").to_str().unwrap()]);
    // The destination copy is kept: only --delete-extras removes destination files
    assert!(e.dst.join("c").exists());
    Ok(())
}

#[test]
fn test_source_guard_refuses_and_leaves_database_unchanged() -> Result<()> {
    let e = env();
    for i in 0..10 {
        put(&e.src.join(format!("f{}", i)), "x", 1_600_000_000);
    }
    e.run(&[])?;
    // Most of the source gone (an empty source root is refused earlier, by the probe)
    for i in 1..10 {
        fs::remove_file(e.src.join(format!("f{}", i)))?;
    }
    let err = e.run(&["--delete-extras"]).unwrap_err().to_string();
    assert!(err.contains("fewer than half"), "{}", err);
    assert_eq!(e.db().counts()?, vec![("synced".to_string(), 10, 10)]);
    assert!(e.dst.join("f9").exists());
    // The operator who expects the drop accepts it; records go, destination files stay
    e.run(&["--accept-source-shrink"])?;
    assert_eq!(e.db().counts()?, vec![("synced".to_string(), 1, 1)]);
    assert!(e.dst.join("f9").exists());
    Ok(())
}

#[test]
fn test_cleanup_deletes_only_extra_files() -> Result<()> {
    let e = env();
    put(&e.src.join("keep.txt"), "keep", 1_600_000_000);
    put(&e.dst.join("extra.txt"), "extra", 1_600_000_000);
    put(&e.dst.join("KEEP.TXT"), "same name in another case", 1_600_000_000);
    // NOCASE in SQLite folds only ASCII; the comparison must fold these too
    put(&e.src.join("AÇÃO.TXT"), "x", 1_600_000_000);
    put(&e.dst.join("ação.txt"), "same name in another case", 1_600_000_000);
    assert_eq!(e.run(&["--delete-extras"])?, 0);
    assert!(e.dst.join("keep.txt").exists());
    assert!(!e.dst.join("extra.txt").exists());
    // On SMB `KEEP.TXT` and `keep.txt` are one file, which must not be deleted
    assert!(e.dst.join("KEEP.TXT").exists() && e.dst.join("ação.txt").exists());
    assert!(fs::read_to_string(&e.log)?.contains("cleanup=done"));
    assert!(e.dst.join(".hsync-tmp").exists(), "the tool's own directory is not an extra file");
    Ok(())
}

#[test]
fn test_resume_from_old_database_with_vanished_file() -> Result<()> {
    let e = env();
    put(&e.src.join("real.txt"), "real", 1_600_000_000);
    // A database of the earlier version, with a pending file that no longer exists
    let old = rusqlite::Connection::open(&e.db)?;
    old.execute_batch(
        "CREATE TABLE files (source_path TEXT PRIMARY KEY, dest_path TEXT NOT NULL,
            created_date INTEGER, changed_date INTEGER, modified_date INTEGER, permissions INTEGER,
            hash TEXT, size INTEGER, status TEXT NOT NULL DEFAULT 'pending')",
    )?;
    for name in ["real.txt", "ghost.txt"] {
        old.execute(
            "INSERT INTO files VALUES (?1, ?2, 0, 0, 0, 420, NULL, 4, 'pending')",
            [e.src.join(name).to_str().unwrap(), e.dst.join(name).to_str().unwrap()],
        )?;
    }
    // A file the earlier version copied, with its hash
    put(&e.src.join("kept.txt"), "kept", 1_600_000_000);
    put(&e.dst.join("kept.txt"), "kept", 1_600_000_000);
    old.execute(
        "INSERT INTO files VALUES (?1, ?2, 0, 0, 1600000000, 420, 'cafe', 4, 'synced')",
        [e.src.join("kept.txt").to_str().unwrap(), e.dst.join("kept.txt").to_str().unwrap()],
    )?;
    drop(old);

    assert_eq!(e.run(&[])?, 2, "a failed file makes the run incomplete");
    assert_eq!(fs::read_to_string(e.dst.join("real.txt"))?, "real");
    assert!(!e.dst.join("ghost.txt").exists());
    // The vanished file is failed instead of staying pending, so later runs scan again
    let failed = e.db().failed_files()?;
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].0, e.src.join("ghost.txt").to_str().unwrap());
    assert!(failed[0].1.as_deref().unwrap().contains("No such file"), "{:?}", failed);
    // The next run scans; the unchanged file keeps the hash the earlier version recorded
    assert_eq!(e.run(&[])?, 0);
    assert_eq!(e.hash("kept.txt").as_deref(), Some("cafe"));
    Ok(())
}

#[test]
fn test_parallel_jobs_copy_each_file_once() -> Result<()> {
    let e = env();
    for i in 0..40 {
        put(&e.src.join(format!("d{}/f{}.bin", i % 4, i)), &format!("{}", i).repeat(1000 + i), 1_600_000_000 + i as i64);
    }
    assert_eq!(e.run(&["--jobs", "3", "--block-size", "1K", "--bwlimit", "50M"])?, 0);
    for i in 0..40 {
        let rel = format!("d{}/f{}.bin", i % 4, i);
        assert_eq!(fs::read(e.dst.join(&rel))?, fs::read(e.src.join(&rel))?, "{}", rel);
    }
    let transfers = fs::read_to_string(&e.log)?.matches("TRANSFERRED").count();
    assert_eq!(transfers, 40);
    Ok(())
}

#[test]
fn test_failing_file_does_not_stop_the_others() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let e = env();
    put(&e.src.join("a.txt"), "a", 1_600_000_000);
    put(&e.src.join("locked.txt"), "secret", 1_600_000_000);
    put(&e.src.join("z.txt"), "z", 1_600_000_000);
    fs::set_permissions(e.src.join("locked.txt"), fs::Permissions::from_mode(0o000))?;
    if fs::File::open(e.src.join("locked.txt")).is_ok() {
        return Ok(()); // running as root: permissions are not enforced
    }
    // A leftover from an interrupted run is removed at startup
    put(&e.dst.join(".hsync-tmp/leftover.tmp"), "partial", 1_600_000_000);
    assert_eq!(e.run(&[])?, 2);
    assert_eq!(fs::read_to_string(e.dst.join("a.txt"))?, "a");
    assert_eq!(fs::read_to_string(e.dst.join("z.txt"))?, "z");
    assert!(!e.dst.join("locked.txt").exists());
    let failed = e.db().failed_files()?;
    assert_eq!(failed.len(), 1);
    assert!(failed[0].1.as_deref().unwrap().contains("Permission denied"), "{:?}", failed);
    assert_eq!(fs::read_dir(e.dst.join(".hsync-tmp"))?.count(), 0);
    Ok(())
}

#[test]
fn test_cleanup_over_the_limit_deletes_nothing() -> Result<()> {
    let e = env();
    put(&e.src.join("keep.txt"), "keep", 1_600_000_000);
    for i in 0..3 {
        put(&e.dst.join(format!("extra{}", i)), "x", 1_600_000_000);
    }
    // The dry run lists what would go and changes nothing, not even the database
    assert_eq!(e.run(&["--delete-extras", "--dry-run"])?, 0);
    assert_eq!(fs::read_to_string(&e.log)?.matches("WOULD_DELETE").count(), 3);
    assert!(!e.dst.join("keep.txt").exists() && !e.dst.join(".hsync-dest").exists());
    assert!(e.db().counts()?.is_empty());

    assert_eq!(e.run(&["--delete-extras", "--max-delete", "2"])?, 2);
    assert!(e.dst.join("extra0").exists() && e.dst.join("extra2").exists());
    assert!(fs::read_to_string(&e.log)?.contains("cleanup=refused"));
    Ok(())
}

#[test]
fn test_unmounted_looking_roots_are_refused() -> Result<()> {
    // New database, empty source (an unmounted share), cleanup requested: nothing is deleted
    let e = env();
    put(&e.dst.join("only_here.txt"), "precious", 1_600_000_000);
    assert!(e.run(&["--delete-extras"]).is_err());
    assert!(e.dst.join("only_here.txt").exists());

    // Destination without its marker (another share mounted, or none): refused
    let e = env();
    put(&e.src.join("a"), "a", 1_600_000_000);
    e.run(&[])?;
    fs::remove_file(e.dst.join(".hsync-dest"))?;
    let err = e.run(&["--rescan"]).unwrap_err().to_string();
    assert!(err.contains("marker"), "{}", err);

    // The same database with other roots: refused
    let mut args = e.args(&[]);
    args.source = Some(e.dst.clone());
    let err = run(args).unwrap_err().to_string();
    assert!(err.contains("another sync"), "{}", err);
    Ok(())
}

#[test]
fn test_lock_and_status_while_another_run_writes() -> Result<()> {
    let e = env();
    put(&e.src.join("a"), "a", 1_600_000_000);
    assert_eq!(e.run(&[])?, 0);
    // Another run: it holds the lock and an open write transaction
    let lock = hsync::utils::RunLock::take(&format!("{}.lock", e.db.display()))?.unwrap();
    let writer = rusqlite::Connection::open(&e.db)?;
    writer.execute_batch("BEGIN IMMEDIATE; UPDATE files SET status = 'pending';")?;
    assert_eq!(e.run(&[])?, 3);
    let lock_path = format!("{}.lock", e.db.display());
    assert_eq!(hsync::utils::RunLock::holder(&lock_path), Some(std::process::id()));
    // WAL lets --status read while the other run writes
    let mode: String = writer.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    assert_eq!(mode, "wal");
    let status = Args::parse_from(["hsync", "--status", "--db", e.db.to_str().unwrap()]);
    assert_eq!(run(status)?, 0);
    drop(writer);
    drop(lock);
    assert_eq!(e.run(&[])?, 0);
    Ok(())
}

#[test]
fn test_symlink_to_file_is_copied_as_its_content() -> Result<()> {
    let e = env();
    put(&e.src.join("target.txt"), "linked content", 1_600_000_000);
    std::os::unix::fs::symlink("target.txt", e.src.join("link.txt"))?;
    std::os::unix::fs::symlink(".", e.src.join("dir_link"))?;
    assert_eq!(e.run(&[])?, 0);
    assert_eq!(fs::read_to_string(e.dst.join("link.txt"))?, "linked content");
    assert!(!fs::symlink_metadata(e.dst.join("link.txt"))?.file_type().is_symlink());
    assert!(fs::read_to_string(&e.log)?.contains("SKIPPED"));
    Ok(())
}

#[test]
fn test_bandwidth_limit_holds_with_several_jobs() -> Result<()> {
    let e = env();
    for i in 0..4 {
        put(&e.src.join(format!("f{}", i)), &"x".repeat(512 * 1024), 1_600_000_000);
    }
    let start = std::time::Instant::now();
    let args = ["--jobs", "2", "--block-size", "64K", "--bwlimit", "1M"];
    assert_eq!(e.run(&args)?, 0);
    // 2 MiB at 1 MiB/s, less a burst of one block per job: at least about 1.8 s
    let elapsed = start.elapsed().as_secs_f64();
    assert!(elapsed >= 1.7, "{:.2} s", elapsed);
    Ok(())
}
