# Technical Specification: High-Volume Streaming Sync Tool

## Problem Statement

### Objective

Reliably migrate approximately **200TiB** of data between two network-mounted storage systems (NFS/SMB) over a shared Gigabit Ethernet link, ensuring minimal impact on concurrent workloads.

### Current Limitations

The standard tools `rsync` is unsuitable for this environment because it:

1. **Wastes Bandwidth:** Operate synchronously (read-then-write) on mounted shares, resulting in inefficient "half-duplex" throughput.
2. **Lacks Control:** Fail to strictly enforce bandwidth limits on kernel-buffered mounts, causing latency spikes for other users.
3. **Blocks on Scan:** Require a full sequential scan before any transfer can begin.

### Environment

- **Network:** Gigabit Ethernet, shared with other workloads.
- **Access:** Source and Destination are mounted network shares (NFS/SMB), possibly `soft` mounts; an unmounted mountpoint looks like an empty, readable directory. No shell access to the servers. The destination may hold files that exist only there.
- **Operators:** The tool is run by people in a terminal and by AI agents or scripts without one, unattended for days. Both must be able to tell, from the exit code, the log and `hsync --status`, whether a run finished, what is left and why.

### Solution

A custom **Producer-Consumer** application is required to:

- **Maximize Throughput:** Decouple read and write operations via a **FIFO queue** to ensure full-duplex streaming, and run several such pipelines in parallel when the destination is slow per stream.
- **Stateful Efficiency:** Utilize a **local SQLite database** to track file state and maintain a transfer backlog, enabling efficient resumption without re-scanning.
- **Parallel Scanning:** Scan source and destination directories in parallel to build the initial backlog quickly.
- **Audit & Sync:** Perform on-the-fly checksum calculation for auditing and synchronize file modification and access times while bypassing strict permission enforcement to avoid network share errors.

### Core Constraints

- Must utilize full-duplex network capabilities (streaming).
- Must operate efficiently on a mix of file sizes (megabytes to gigabytes).
- Must be resumable over a multi-week process.
- Must never leave a partially written file under a final destination name.
- Must never delete destination files, or database records, on the basis of a source or destination that is unmounted, unreachable or was not fully read.
- One failing file must not stop the run; an outage must not mark files as failed.

---

## 2. Architectural Design

The application operates in two phases: a **Scan Phase** followed by a **Transfer Phase** using a **Producer-Consumer (FIFO Queue)** architecture.

### 2.1. Startup Behavior

1. **Arguments:** Invalid arguments exit with code 1 (the argument parser's own default code is overridden).
2. **Run lock:** The tool takes an advisory exclusive lock (`flock`) on `<db>.lock` and writes its PID into it; a crash or kill releases the lock. If another process holds it, the tool prints that PID to standard error and exits with code 3, writing nothing to the log.
3. **Roots:** Both roots are made absolute and normalized (no trailing slash). The destination root must already exist; it is never created.
4. **Destination marker:** On the first run of a database the tool creates the empty file `.hsync-dest` in the destination root. On later runs it must be present; otherwise the destination is unmounted or wrong, and the tool exits with code 1.
5. **Database identity:** The database stores the two roots (see 3.3). If it holds different roots, the tool exits with code 1 and prints the stored and the given roots. A database created by an earlier version (no stored roots) is accepted only if every `source_path` and `dest_path` lies under the given roots at a path-component boundary; only then are the roots stored and the schema migrated, together, keeping all hashes; a refused database is left unchanged. An older version takes no run lock, so a database must not be migrated while an older version is using it.
6. **Temporary directory:** Before the transfer phase, the probe runs (the destination may have gone during a long scan), and then the tool's own temporary directory `.hsync-tmp/` in the destination root is emptied; the number of leftover files removed is logged.
7. **Mode selection:**
   - **If the database has pending files:** Skip scan, resume transfer phase from backlog.
   - **Otherwise:** Run full scan phase, then transfer phase.

After all transfers complete (backlog empty), the next run performs a full rescan to detect new or changed files and to retry `failed` files.

### 2.2. Probe

The probe checks that the source root can be listed and is not empty, and that the destination root can be listed and holds the marker. It is bounded by the mount's own timeout. It runs at the end of the scan (2.3), before the transfer phase, after every I/O error or source file not found in the transfer (in the thread that met the error, before that thread goes on, so it sees the roots as they were at the error), and before every deletion (3.4).

When the probe fails, the job that ran it waits `--retry-interval-seconds` and probes again; the file it was working on keeps its status. After `--retry-attempts` consecutive failed probes the tool exits with code 1. No space or quota left on the destination, and any database error, exit with code 1 at once.

### 2.3. Scan Phase

- **Parallel Execution:** Source and destination directories are scanned in parallel (one thread each, not synchronized to each other).
- **Excluded:** The destination's `.hsync-dest` and `.hsync-tmp/` are not part of the destination tree.
- **Entries:** A symbolic link to a file counts as that file, whose content is copied. Other entries that are not regular files (links to directories, devices, sockets) are skipped and logged (`SKIPPED`).
- **Scan Errors:** An entry that cannot be read (directory listing or metadata error) is counted and logged (`SCAN_ERROR`). An entry that disappears during the scan (not found) is treated as absent, not as an error.
- **End of scan:** After both walks the probe runs once (in a dry run of a new database, without the marker check). If it fails, a root went during the walk and its listing may be empty or partial: the scan is abandoned, its transaction rolled back, and the tool exits with code 1.
- **Source Guard:** If the source scan finds fewer than half of the source files the database knows, the scan is refused: the database is not changed and the tool exits with code 1. An operator who expects the drop runs again with `--accept-source-shrink`.
- **Database Update:** The two scans' results go into temporary tables, and SQL statements in one transaction update the database, so that an interrupted scan leaves the previous state intact, with this effect:
  - Every source file has a record. It is `synced` if the destination file exists with the same mtime and size, `pending` otherwise. A `failed` file that still needs transfer becomes `pending`.
  - The hash is kept for files whose mtime and size did not change.
  - Records of files no longer in the source are removed, unless the scan had errors (their absence may be caused by the error).
  - The scan's completion time and error count are stored.
- **Dry Run:** With `--dry-run`, the scan runs even if files are pending, through the same steps as a normal run (migration included), inside a transaction that is rolled back at the end. The tool reports the files and bytes it would transfer and, with `--delete-extras`, logs one `WOULD_DELETE` line per cleanup candidate (from the same SQL as cleanup) and whether the deletion limit would refuse cleanup. It changes nothing in the database or on the destination (it creates neither the destination marker nor a database file that does not exist) and exits with 0, or 1 if a guard refuses.

### 2.4. The Pipeline (Queue)

- **Structure:** A FIFO queue (default 20 slots, configurable) per transfer job (see 2.7). It carries each file's data blocks in order, ending with the file's hash, or with an abort if the reader failed.

### 2.5. The Reader (Producer)

- **Source:** Reads files from the pending backlog in the database (not filesystem scan).
- **Processing:**
  - Reads each pending file in blocks (default 5MiB).
  - Calculates the checksum incrementally while reading.
  - Feeds blocks into the queue, and at the end the hash.
  - If reading fails, or the file's size at end of read differs from its size at open, the reader sends an abort for the file.

### 2.6. The Writer (Consumer)

- **Operation:** Writes each file into a temporary file in `.hsync-tmp/`, kept open from first to last block (not reopened per block). Temporary names do not depend on the length of the destination name. Every 64 MiB written, the writer starts sending that chunk to the server and waits for the chunk before it (`sync_file_range`), so a file's unsent data stays about two chunks instead of piling up in the page cache and stalling the final `fsync`. On systems without `sync_file_range`, only the final `fsync` flushes.
- **Completion:** The data is flushed to the server (`fsync`) and the file closed, both checked for errors; the source `mtime` and `atime` are set on it (not permissions; `ctime` cannot be set); then it is renamed to its destination path, creating parent directories and replacing any existing file. Only then is the record marked `synced` with its hash, and a `TRANSFERRED` line logged.
- **Abort and errors:** On an abort or any error, the temporary file is removed.
- **Notes:** On SMB, replacing a file by rename may not be atomic: if the rename fails, the destination may lack the file until it is transferred again. While a file is replaced, the destination holds both the old file and the temporary copy.

### 2.7. Errors and Parallel Jobs

- **Per-file errors:** After an error on a file (open, read, write, flush, close, metadata, rename, or source not found), the probe runs. If it passes, the file is marked `failed` with the error text (logged as `FAILED`) and the job moves on; the next run's scan retries it. If it fails, see 2.2.
- **Jobs:** The transfer phase runs `--jobs N` (default 1) independent producer–consumer pairs. Each takes the next pending file from a shared backlog; no file is given to two jobs.
- **Bandwidth Limit:** `--bwlimit` applies to the total of all jobs, averaged over a few seconds; a pause does not produce a burst afterwards.
- **Database:** Each job's updates are short transactions.

---

## 3. Functional Requirements

### 3.1. Transfer & Integrity

- **Streaming:** Read and write operations must occur concurrently via the queue to ensure pipeline efficiency.
- **Bandwidth Limiting:** The tool must enforce a configurable speed limit (e.g., 20MiB/s).
- **Checksums:**
  - Computed on-the-fly during the read phase.
  - **Algorithm:** User-configurable (MD5, SHA1, SHA256, BLAKE2b).
  - **Usage:** Stored in database/log for audit. **No read-back verification** is performed after writing.

### 3.2. File Skipping & Overwrite Strategy

- **Skip Criteria:** Destination file exists **AND** destination `mtime` == source `mtime` **AND** destination `size` == source `size`.
- **Overwrite:** If a file is not skipped, it is overwritten entirely, through the temporary file of 2.6.
- **Partial Files:** No support for resuming mid-file. If a transfer is interrupted, the specific file being transferred is restarted from offset 0 on the next run.

### 3.3. State Management (Resumability)

- **Database:** SQLite in WAL journal mode, with a busy timeout, on a local filesystem (WAL does not work over network shares). Other processes can read it while a run is active.
- **Location:** Database file path must be user-configurable.
- **Sync table (one row):** source and destination roots; creation time; last scan completion time and error count.
- **Schema (files):**

| Field          | Description                                      |
|----------------|--------------------------------------------------|
| Source Path    | Full source path (primary key)                   |
| Dest Path      | Full destination path                            |
| Created Date   | Source `atime` (historical column name)          |
| Changed Date   | Source `mtime` (historical column name)          |
| Modified Date  | Source `mtime`                                   |
| Permissions    | Source mode bits (stored for record only)        |
| Hash           | Checksum (null until file is transferred)        |
| Size           | File size in bytes                               |
| Status         | `pending` (needs transfer), `synced` (complete), `failed` (see Last Error) |
| Last Error     | Text of the error that made the file `failed`, or null |

- **Resume Logic:** See 2.1.

### 3.4. Mirroring (Cleanup)

- **Default State:** **Disabled** (copy/overwrite only).
- **When it runs:** After the transfer phase, only in a run whose scan ran in this run without scan errors. In a resumed run (no scan) cleanup does not run, and the summary says so.
- **Candidates:** Computed in SQL from the scan's temporary tables: destination files with no source file at the same relative path, compared ignoring case, Unicode-aware (lowercase and NFC, computed by the tool, since SQLite's `NOCASE` folds only ASCII), because on SMB a destination `ação.txt` is the same file as a source `AÇÃO.TXT` and must not then be deleted, according to the scan.
- **Deletion Limit:** If the candidates exceed `--max-delete` (default 1000 files), cleanup is refused as a whole: nothing is deleted, the count and bytes are reported, and the run ends with code 2. The operator checks the list with `--dry-run` and raises the limit explicitly.
- **Checks per file:** Before deleting a candidate, the probe runs (2.2); the source path must return "not found" (any other result leaves the file and is logged as `KEPT`); and the destination file must still have the size and mtime seen by the scan.
- Each deletion is logged (`DELETED`).

---

## 4. User Interface & Reporting

### 4.1. Console Output

- **Progress:** Every `--progress-interval-seconds` (default 60), in every phase, a `PROGRESS` line on standard output and in the log: phase, files and bytes done and remaining, total rate, backlog ETA, and the current file of each job.
- **Resume Feedback:** Indicate when resuming from existing backlog vs. performing fresh scan.

### 4.2. Logging

- **Audit Log:** Plain text, one event per line: timestamp, event keyword (`START`, `SCAN_ERROR`, `SKIPPED`, `TRANSFERRED`, `FAILED`, `WAIT`, `WOULD_DELETE`, `DELETED`, `KEPT`, `PROGRESS`, `SUMMARY`), then `key=value` fields.
- **Configuration:** Log file path must be user-configurable.
- **Content:** Success/failure status, source path, destination path, checksum (if transferred), timestamp.
- **Run delimiters:** Each run starts with a `START` line (version, arguments, mode: `sync` or `dry-run`) and ends with a `SUMMARY` line. A `START` without a `SUMMARY` means the run was killed or crashed.
- **WAIT:** Each failed probe (2.2) is logged with the attempt number and the error.

### 4.3. Run Summary and Exit Codes

- **Summary:** At the end of every run that took the lock, a `SUMMARY` line goes to the log and to standard output: completion time of the scan the run is based on; files and bytes transferred; counts of `pending` and `failed` files; scan errors; files deleted; cleanup outcome (`off`, `skipped_no_scan`, `refused`, `done`); exit code. A one-line plain-language verdict follows on standard output (e.g. `Sync completed.`, or `Sync INCOMPLETE: 12 failed; see hsync --status --failed`).
- **Exit Codes:**
  - `0`: complete — no file `pending` or `failed`, the last scan had no errors, and cleanup (if requested) was not refused.
  - `2`: finished, incomplete — files `failed`, scan errors, or cleanup refused; the summary says which.
  - `1`: aborted — probe failing after the last attempt, no space, database error, source guard, destination marker or identity refusal, invalid arguments.
  - `3`: another run holds the lock; try later.
- "Exit 0" means complete as of the scan named in the summary.

### 4.4. Status

- `hsync --status [--db <db>] [--failed]` (same default database as a sync) needs no `--source` or `--dest`, opens the database read-only, without migrating it and without taking the run lock, and works while a run is active. It prints `key=value` lines: roots; last scan time and error count; files and bytes per status; and the PID of the run holding the lock, if any. `--failed` lists every `failed` file with its error. Live rate and ETA are in the `PROGRESS` lines.
- On a database of an older version it reports what the old schema holds.
- The existing invocation (`hsync --source ... --dest ...`) is unchanged.

---

## 5. Configuration Summary

The tool must accept arguments/config for:

| Option             | Description                                  | Example                |
|--------------------|----------------------------------------------|------------------------|
| Source Path        | Path to source directory                     |                        |
| Destination Path   | Path to destination directory                |                        |
| Database Path      | Local database file path                     |                        |
| Log File Path      | Audit log file path                          |                        |
| Bandwidth Limit    | Maximum transfer speed, total of all jobs    | `--bwlimit 20M`        |
| Hash Algorithm     | Checksum algorithm to use                    | `--checksum sha256`    |
| Mirror Mode        | Enable deletion of extra files (default: off)| `--delete-extras`      |
| Deletion Limit     | Maximum files cleanup may delete (default: 1000) | `--max-delete 50000` |
| Dry Run            | Scan and report only; change nothing         | `--dry-run`            |
| Status             | Report the database's state and exit (4.4)   | `--status --failed`    |
| Source Shrink      | Accept a source with less than half the known files | `--accept-source-shrink` |
| Rescan             | Force full rescan, ignoring existing backlog | `--rescan`             |
| Block Size         | Size of transfer blocks (default: 5MiB)      | `--block-size 1M`      |
| Queue Capacity     | Size of the block queue per job (default: 20)| `--queue-capacity 50`  |
| Jobs               | Parallel transfer jobs (default: 1)          | `--jobs 3`             |
| Retry Attempts     | Consecutive failed probes before giving up (default: 10) | `--retry-attempts 5`   |
| Retry Interval     | Seconds between probes (default: 60)         | `--retry-interval-seconds 30` |
| Progress Interval  | Seconds between progress lines (default: 60) | `--progress-interval-seconds 10` |

---

## 6. Quality Assurance & Tooling

### 6.1. Automated Testing

- The project must include **automated integration tests** to verify core functionality, including:
  - Full synchronization flow.
  - File skipping logic, including names differing only in case.
  - File truncation/update handling.
  - Mirroring/Cleanup, including the deletion limit and the per-file checks.
  - Bandwidth limiting enforcement, with one and several jobs.
  - No partial file under a final name after an interrupted or aborted transfer.
  - A failing file does not stop the others and ends `failed` with exit code 2; a failed probe marks no file `failed`.
  - An empty (unmounted-like) source or destination: no records removed, no files deleted, exit code 1.
  - Source guard, destination marker, identity and lock refusals, with their exit codes.
  - An interrupted scan leaves the database as before.
  - An older database, with a `pending` record whose source file is gone, is migrated, keeps its hashes, and the record ends `failed` instead of blocking later scans.
  - `--dry-run` changes neither destination nor database.
  - `--status` reads a database while a run is writing to it.
  - Several jobs never transfer the same file.

### 6.2. Code Coverage

- The project must include tooling to measure and report **code coverage**.
- A script (e.g., `coverage.sh`) must be provided to easily generate these reports.

### 6.3. Benchmarking

- The project must include **throughput benchmarks** for the supported hash algorithms (MD5, SHA1, SHA256, BLAKE2b).
- Benchmarks are implemented using Criterion and are run with `cargo bench`.
- Benchmarks are separate from the production binary and do not affect the final tool.

### 6.4. Verification

- A standalone verification script (e.g., `verify.sh`) must be provided to demonstrate the tool's functionality in a clean environment, performing:
  - Setup of test data.
  - Execution of the sync tool.
  - Validation of transferred files (existence and content).
  - Validation of database and log file creation.
