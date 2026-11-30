# hsync: High-Volume Streaming Sync Tool

A high-performance application designed to reliably migrate large datasets between network-mounted storage systems (NFS/SMB).

## Features

- **Producer-Consumer Architecture**: A reader and a writer joined by a queue, for full-duplex throughput; `--jobs N` runs N reader-writer pairs in parallel for destinations that are slow per stream.
- **Resumable**: Uses a local SQLite database (WAL, readable during a run) to track file state, enabling immediate startup and efficient resumption.
- **Bandwidth Limiting**: Configurable transfer speed limit, shared by all jobs.
- **Integrity**: On-the-fly checksum calculation and metadata synchronization (mtime, atime). Each file is written to `.hsync-tmp/` in the destination root and renamed into place after `fsync`, so a final name never holds a partial file.
- **Failures**: An error on one file marks that file `failed` and the run goes on, but only after a probe confirms that the source root lists files and the destination root holds its `.hsync-dest` marker; otherwise the run waits for the roots to return. An unmounted share looks like an empty directory, so the probe, the marker, and a guard that refuses a scan finding fewer than half the files the database knows (override: `--accept-source-shrink`) keep an outage from marking files failed or deleting destination files. No space or quota left on the destination ends the run without a probe.
- **Mirroring**: Optional cleanup of extra files at the destination (`--delete-extras`), refused above `--max-delete` files (default 1000); `--dry-run` scans and reports what it would transfer and, with `--delete-extras`, delete (`WOULD_DELETE` lines in the log), changing nothing.

## Usage

```bash
hsync --source /mnt/source --dest /mnt/dest --db sync.db --log sync.log --jobs 3
hsync --status --db sync.db --failed
```

All options are in `hsync --help`. Every run that takes the lock writes a `START` and a `SUMMARY` line to the log; `PROGRESS` and `SUMMARY` lines also go to standard output.

| Exit code | Meaning |
|---|---|
| 0 | Complete: nothing pending or failed, no scan errors, cleanup (if requested) not refused. A resumed run does not scan, so it skips cleanup (`cleanup=skipped_no_scan`) |
| 1 | Aborted: invalid arguments, roots unavailable after the retries, no space, database error, or a refusal (source shrank, destination marker missing, database of another sync) |
| 2 | Finished but incomplete: the `SUMMARY` line says why; `--status --failed` lists failed files |
| 3 | Another run holds the database's lock; try later |

A database written by an earlier version is migrated on its first run, keeping its hashes; its first scan also removes records of files no longer in the source. Earlier versions take no lock, so do not run this version on a database an earlier version is using.

## Build

```bash
cargo build --release
```

## Benchmarks

Run hash algorithm throughput benchmarks with:

```bash
cargo bench
```

This benchmarks MD5, SHA1, SHA256, and BLAKE2b, through the hasher the transfer uses, at block sizes from 1 KiB to 5 MiB. Results are saved to `target/criterion/`.

## Specification

This implementation adheres to the requirements defined in [Specification.md](Specification.md).

## License

Licensed under either of

- Apache License, Version 2.0
   ([LICENSE-APACHE](LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license
   ([LICENSE-MIT](LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.

## Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
