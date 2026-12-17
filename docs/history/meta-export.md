# The daily metadata export (D49)

Based on an earlier revision. Operator steps are in `docs/runbook.md` ("日次の書き出し"
and "日次の書き出しを R2 に写す"). The code is `crates/argus-panoptes/src/export.rs` (write and
retention) and `backup.rs` (restore).

D49: the daily export is zstd-compressed, 7 daily and 4 weekly generations are kept locally, and
each generation is copied to R2 by a host-side rclone job, which applies the same retention there.
Argus holds no R2 credentials and never talks to R2.

## 1. Format

A generation is two files, both mode 0600:

- `meta-<day, 10 digits>-<first 12 hex of the sha256>.jsonl.zst`: the version 2 JSONL (header line,
  one schema 2 row per line, footer with the row count) with header `version: 3`, zstd level 1
  (section 7) with a content checksum.
- the same name with `.manifest.json`: `format_version` 3, `schema_version`, `file`, `sha256` and
  `size` of the compressed file, `rows` by kind (`id_tombstone`, `address_tombstone`, `kind5`,
  `replacement`, `exclusion`), `created_at`, `generation_kind`, `store_id`, `batch`.

Write order: temporary data file, fsync, rename, directory fsync, then the manifest the same way.
**A generation is complete exactly when its manifest exists**; that is the "ready for upload" rule.
The name carries the digest, so exporting a day again never leaves a manifest beside bytes it does
not describe. Leftovers of an interrupted export (temporary files, data without a manifest, a
manifest without data) are removed by the next export.

## 2. Retention

Newest first by (day, `created_at`, batch):

1. of one day and one store only the newest generation stays;
2. the 7 newest generations stay, whatever their kind and whatever gaps lie between them;
3. of the older ones, the 4 newest `weekly` ones stay.

So about 11 generations, reaching back about five weeks. `weekly` is decided when the generation is
written: no complete generation of the same store exists for another day of the same ISO week
(Monday to Sunday, UTC), so it is the first export of the week, whichever weekday that is. Replacing
the weekly generation of a day keeps it `weekly`.

Removal happens only after the new generation is complete, and the new one is never removed, also
when it sorts as old because the clock went back. Only regular files with the names above
(and `meta-<day>.jsonl` of earlier releases) are candidates: `.argus-backup-volume`, directories such
as `v4.5-aside`, symlinks and other files are never touched, and a manifest that cannot be read or
parsed is neither counted nor removed. The export a `--restore-meta` run read is kept by that process.

"7 daily plus 4 weekly" is read as 7 newest plus 4 **older** weekly ones, so the weekly ones add
history instead of overlapping the daily window.

The slots are shared by all stores, while `weekly` is decided within one store. In the week a new
store starts (a fresh data directory on the same backup volume), the old and the new store can each
have a `weekly` generation of that week, and the two take two of the 4 slots until they age out.
Nothing of the current store is lost. Counting the slots per store would instead keep the weekly
generations of a store that is gone for ever.

An export dated more than an hour past the clock (made while it was ahead) is not counted as the
newest by `argus_backup_last_success_timestamp_seconds` or by the R2 job's metric, which would hide
that nothing succeeds since; both say so (`backup_future_dated` in the ingest log). It keeps its
place in the retention order.

## 3. Restore

`--restore-meta` reads a version 3 file only with its manifest beside it. A file named
`*.jsonl.zst`, or starting with the zstd magic, is treated as one, whatever else is wrong with it.
It checks before anything is decompressed: format version, schema version, size, sha256 (of the same open file).
The header must match the manifest, and the rows by kind are compared after they were loaded into
the staging database and before it replaces `meta.redb`. A refusal says which of these failed.
A compressed file without a manifest and a decompressed version 3 file are refused. Uncompressed
versions 1 and 2 are read as before (footer row count, store identity, batch not ahead of the
index). C21 is unchanged: the same rows are restored.

## 4. Running beside ingest

The writer takes a redb read transaction between two batches and hands it to a thread; the thread
serializes, compresses, hashes, writes and applies the retention. The writer is held only for
taking the snapshot and starting the thread (`pause_us` of `backup_started`). The long read
transaction keeps redb from reusing the pages it can see until the export ends, so `meta.redb` may
grow while ingest writes during an export (measured below).

- One export per UNIX day while ingest runs; `--once` exports before it exits, on its own thread of
  control (nothing else is left to do).
- **Failure** (no space, I/O, metadata read, removal of old ones): the partial files are removed,
  the previous generations stay, `backup_failed` is logged with a fixed message, `reason` and
  `os_error` only, `argus_backup_failed_total{reason}` is counted and
  `argus_backup_last_failure_timestamp_seconds` is set. Ingest goes on.
- **Retry.** `no_space` and `io` failures are tried again on the same day, an hour apart, at most
  three times (each attempt counted); the others wait for the next day or a restart.
  `ArgusMetaExportFailed` compares the failure gauge with the success gauge, so it stays until an
  export succeeds. The failure gauge starts at 0, so a restart ends the alert; a day without a
  generation is exported again at that start, and a lasting failure sets it again. A failed removal
  of old exports on a day that has its generation is forgotten by a restart.
- **SIGTERM**: the export is cancelled between rows, its temporary file is removed, and the thread
  is joined before the database closes, inside the shutdown bound. Data is synced every 32 MiB so that
  the last fsync, which cannot be interrupted, stays short. The expiry maintenance step
  (`prune_expired` and the publication collection) polls the same request and abandons its
  transaction. `prune_expired` polls every 256 rows and ends the walk of its two tables there, so
  the time to stop does not grow with them.

## 5. R2

`deploy/maintenance/r2-meta-export.sh` is the example host job (rclone, jq, flock). It applies the
numbers and the order of section 2, but not Argus's two exceptions, which it cannot see: the
generation a `--restore-meta` run read, and a new generation that sorts as old after a clock
rollback. Argus keeps them locally outside the rule; the job neither uploads them nor keeps them on
R2 when the rule drops them. Both end with later exports; copy such a generation by hand if it must
be off site. The job never removes from R2 a generation that the rule keeps. It uploads only
complete generations that the retention keeps, reads each data file back and compares the sha256
before uploading the manifest, and removes only by the retention rule applied to what R2 holds plus
what it lacks. `tests/r2-meta-export.sh` runs it against a stub `rclone` (part of `just check`). It
was also run by hand with rclone 1.70.3 against a local `rclone serve s3`: the first run uploaded
exactly the kept generations, a second did nothing, and adding a weekly one uploaded one and removed
one. Nothing was run against R2.

## 6. Behaviour on an earlier revision

The tests were written first. All six of `tests/export.rs` failed there: the export was
`meta-<day>.jsonl` with no manifest; 30 generations were kept; a full backup volume ended ingest
("cannot create metadata file: No space left on device (os error 28)"); and input was not committed
until the export had finished.

## 7. Measurements

2026-12-08, release build, local SSD, 32 threads (another worker's tests were running; load 3 to
5), `systemd-run --user --scope -p MemoryMax=1G -p MemorySwapMax=0`, so redb takes the 128 MiB
cache it would under that limit. The store is the synthetic one of `docs/schema2.md` section 5
(`schema2-bench`, 7,230,000 deletions, 15,178,035 ID tombstones and 7,230,000 `Kind5` rows, 22,408,035
rows in all). `crates/argus-panoptes/examples/export-bench.rs` exports it with `ExportJob`; the
restore is the real `argus ingest --once --restore-meta`; the last block is a running `argus ingest`
on the restored store.

| | measured |
| --- | --- |
| uncompressed JSONL | 3,867 MB (`schema2-bench`: 78 s to write it) |
| compressed export | 1,291 MB (33.4 %) |
| export time | 52 to 59 s |
| export peak RSS | 137 MB (export alone) |
| restore (verify, decompress, load 22.4 M rows) | 124 s, peak RSS of the whole `--once` run 258 MB |
| then open check of the restored 2.3 GB file | 10 s |
| writer pause (`pause_us`: take the snapshot, start the thread) | 75 to 108 µs |
| spool file of 100 events committed during the export | p50 109 ms, p95 139 ms, max 152 ms (86 files) |
| the same in the minute after it | p50 134 ms, p95 172 ms, max 273 ms (95 files) |
| `meta.redb` during an export with those commits | did not grow (2,282 MB before and after) |
| ingest peak RSS while exporting beside input | 334 MB (resident while exporting: up to 237 MB) |
| SIGTERM 30 s into the export | process exited 0 in 130 ms, no file left |

- **Level.** zstd level 3 was the starting point. On the whole 3,867 MB export (zstd 1.5.7 CLI,
  one thread): level 1 1,291 MB in 24 s, level 3 1,384 MB in 52 s; on a 500 MB sample level 6 was
  larger still. The rows are mostly random hex, so the longer match search finds nothing worth
  coding. With level 3 the same `export-bench` run took 115 to 131 s and the restore 131 s.
- **Disk.** 11 kept generations and one being written are about 15.5 GB at this scale (17 GB in the
  runbook leaves a margin). Before D49: 30 uncompressed generations, about 110 GB.
- **Memory.** Without a memory limit redb sizes its cache from the host, so the peak RSS of
  `export-bench` is then over 1 GB; that is the cache, not the export.
- **Growth.** The commits during the export fitted in the free pages of the file. A store with less
  free space, or much more input during an export, may grow it; redb reuses the pages after the
  export ends.

The store, the exports and the restored data were written under the worktree's `.tmp` and deleted
after the measurement.

## 8. Tests

| test | what it holds |
| --- | --- |
| `tests/export.rs` (the `argus` binary) | manifest fields; restore of v1, v2 and v3 gives the same recovery rows; tampered, truncated, missing or wrong manifest refused; 7 + 4 retention leaves the marker, an aside directory and other files; a full tmpfs (bwrap) stops neither `--once` nor the running ingest; a failed export is retried and succeeds once there is room; SIGTERM during a 600,000-row export leaves nothing, input committed beside it |
| `crates/argus-panoptes/tests/export_retention.rs` | week boundaries and gaps; the new generation stays after a clock rollback; same-day replacement; another store's generations; a stopped export and leftovers; the restore source stays |
| `export.rs` unit tests | the retry schedule (hourly, three times, only `no_space` and `io`); ISO weeks start on Monday; the weekly rule for exports without a manifest; the 7 newest with gaps |
| `resolve_stop.rs` | a stopped maintenance step changes nothing |
| `argus-meta` unit test | a stop ends the walk of an expiry at the next poll |
| `tests/r2-meta-export.sh` | the host job |
| `deploy/alloy/meta-export-alerts.test.yaml` | the three alerts |

## 9. Limits and open points

- Exports of earlier releases count as generations, so the first export after the upgrade removes
  most of the up to 30 that were kept. Copy them elsewhere first if they are still wanted.
- The temporary files an earlier release left after a crash (`.tmpXXXXXX`) are not removed.
- After the third retry, or a failure that is not retried, the next attempt is the next day's.
- `--restore-meta` still applies only when the metadata is unusable, as before.

## 10. Verification

At an earlier revision, after the fixes of the cross-model review:

| command | result |
| --- | --- |
| `just check`, three runs | passed three times, 357 tests each, 0 failed, 7 ignored |
| `just e2e` | 172 passed, 0 failed, 2 ignored |
| `just check-data`, `just check-strfry` | passed |
| `cargo test -p argus-artemis` | 33 passed |
| `promtool check rules` and the four alert test files | passed |

The measurements of section 7 were taken at an earlier revision, before those fixes.
