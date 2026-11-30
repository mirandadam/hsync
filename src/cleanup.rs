use crate::pipeline::PipelineConfig;
use crate::utils::{is_reserved, Logger};
use anyhow::{bail, Result};
use std::fs;
use std::io::ErrorKind;
use walkdir::WalkDir;

/// Deletes destination files whose source is confirmed absent. Refuses to run (error, nothing
/// deleted) unless this run's scan read the whole source and the source root lists files: an
/// unmounted share is an empty, readable directory, and every file would look extra.
pub fn run_cleanup(config: &PipelineConfig, logger: &Logger, scan_errors: Option<u64>) -> Result<()> {
    match scan_errors {
        None => bail!("Cleanup refused: no scan ran in this run (resumed from backlog)"),
        Some(n) if n > 0 => bail!("Cleanup refused: {} source entries could not be read", n),
        _ => {}
    }
    if fs::read_dir(&config.source_dir)?.next().is_none() {
        bail!("Cleanup refused: source root {:?} is empty", config.source_dir);
    }
    println!("Starting cleanup phase...");
    let mut deleted_count = 0;

    let walk = WalkDir::new(&config.dest_dir).into_iter().filter_entry(|e| {
        !is_reserved(e.path().strip_prefix(&config.dest_dir).unwrap_or(e.path()))
    });
    for entry in walk {
        let entry = entry?;
        if entry.file_type().is_dir() {
            continue;
        }

        let dest_path = entry.path();
        let relative_path = dest_path.strip_prefix(&config.dest_dir)?;
        let source_path = config.source_dir.join(relative_path);

        // Live check: only "not found" confirms absence; any other error keeps the file
        match fs::symlink_metadata(&source_path) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Ok(_) => continue,
            Err(e) => {
                logger.log(&format!("Kept extra (source check failed): {:?} ({})", dest_path, e))?;
                continue;
            }
        }
        if let Err(e) = fs::remove_file(dest_path) {
            eprintln!("Failed to delete extra file {:?}: {}", dest_path, e);
            logger.log(&format!("Failed to delete extra: {:?} ({})", dest_path, e))?;
        } else {
            println!("Deleted extra file: {:?}", relative_path);
            logger.log(&format!("Deleted extra: {:?}", dest_path))?;
            deleted_count += 1;
        }
    }

    println!("Cleanup completed. Deleted {} files.", deleted_count);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::HashAlgorithm;
    use std::fs::File;
    use std::path::PathBuf;

    #[test]
    fn test_cleanup() -> Result<()> {
        let source_dir = PathBuf::from("test_cleanup_source");
        let dest_dir = PathBuf::from("test_cleanup_dest");
        let log_path = "test_cleanup.log";

        let _ = fs::remove_dir_all(&source_dir);
        let _ = fs::remove_dir_all(&dest_dir);
        let _ = fs::remove_file(log_path);

        fs::create_dir_all(&source_dir)?;
        fs::create_dir_all(&dest_dir)?;

        // Create file in source
        File::create(source_dir.join("keep.txt"))?;
        // Create same file in dest
        File::create(dest_dir.join("keep.txt"))?;
        // Create extra file in dest
        File::create(dest_dir.join("extra.txt"))?;

        let config = PipelineConfig {
            source_dir: source_dir.clone(),
            dest_dir: dest_dir.clone(),
            bw_limit: None,
            db_path: "test_cleanup.db".to_string(),
            log_path: log_path.to_string(),
            hash_algo: HashAlgorithm::Sha256,
            block_size: 5 * 1024 * 1024,
        };
        let logger = Logger::new(log_path);

        run_cleanup(&config, &logger, Some(0))?;

        assert!(dest_dir.join("keep.txt").exists());
        assert!(!dest_dir.join("extra.txt").exists());

        // Cleanup
        fs::remove_dir_all(source_dir)?;
        fs::remove_dir_all(dest_dir)?;
        fs::remove_file(log_path)?;
        let _ = fs::remove_file("test_cleanup.db");

        Ok(())
    }

    #[test]
    fn test_cleanup_refusals_delete_nothing() -> Result<()> {
        let source = tempfile::tempdir()?;
        let dest = tempfile::tempdir()?;
        let only_in_dest = dest.path().join("only_in_dest.txt");
        File::create(&only_in_dest)?;
        let config = PipelineConfig {
            source_dir: source.path().to_path_buf(),
            dest_dir: dest.path().to_path_buf(),
            bw_limit: None,
            db_path: String::new(),
            log_path: String::new(),
            hash_algo: HashAlgorithm::Sha256,
            block_size: 1024,
        };
        let logger = Logger::new(dest.path().join("log").to_str().unwrap());

        // Empty source root (what an unmounted share looks like), scan errors, no scan in this run
        for (errors, reason) in [(Some(0), "is empty"), (Some(3), "could not be read"), (None, "no scan")] {
            let err = run_cleanup(&config, &logger, errors).unwrap_err().to_string();
            assert!(err.contains(reason), "{:?}: {}", errors, err);
            assert!(only_in_dest.exists(), "{:?} deleted a file", errors);
        }

        // A source file makes the root non-empty: the extra file is now deleted
        File::create(source.path().join("other.txt"))?;
        run_cleanup(&config, &logger, Some(0))?;
        assert!(!only_in_dest.exists());
        Ok(())
    }
}
