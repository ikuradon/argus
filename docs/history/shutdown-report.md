# Graceful ingest shutdown and visible database open

Owner-facing numbers are summarised at the end of section 1.

> **Rework 1 (D46, section 13) supersedes the scheduled in-process check described in sections 10.2,
> 10.3, 10.5 and parts of 10.6 and 12.** The running ingest no longer copies or checks `meta.redb`;
> the full check runs only against a stopped store (before an upgrade or restart, and in a weekly
> maintenance step). The rest (the fast path, serve shutdown) stands, with the fixes in section 13.

## 1. Summary

- `argus ingest` now stops cleanly on SIGTERM and SIGINT: it finishes at a batch boundary, drops the
  live channel so relay workers abandon their windows, closes the redb file cleanly, and exits 0.
  The whole shutdown is bounded (`shutdown_seconds`, default 45 s); past the bound it logs
  `shutdown_timeout` / `reason: bound_exceeded` and exits 1.
- The metadata open is visible: fixed phases, a 10 s "still opening" line, repair stages, metrics.
- `docker stop` gets 60 s (`stop_grace_period: 60s`, `-t 60`), and `night.sh` reserves that time
  before the 05:00 JST cutoff.
- **Key finding (read this).** A multi-minute silent start observed on a production-size store was not only the repair. `Writer::open`
  validates `meta.redb` on **every** start by copying the whole file and running redb's full
  integrity check on the copy (the S2a "read-only validation" fence, an earlier revision), and only then opens
  the real file, which repairs it if the last stop was a kill. A graceful stop removes the second
  step (the repair) but **not the first**. Measured at 3.25 GB: clean start 42 s, start after a
  kill 83 s. From the bytes actually read, a start costs about 2.2x the file in reads when
  clean and about 3.3x after a kill, so on a larger file or a slower disk it takes minutes. **D45 (section 10) removes the first step
  for a proven clean close**: a start after SIGTERM now takes 0.08 s at 3.25 GB (was 42 s). The full
  integrity check moved to a schedule (about daily, on a copy) and to `argus meta-check`.
- `argus serve` now also stops gracefully (section 11): 1001 close for every WebSocket, no CLOSED,
  in-flight HTTP finishes, bounded (20 s), exit 0 or 1.

## 2. What the observation was

The observed facts (reads of several times the file size, exactly the file size written once, no
output for minutes, a `docker stop -t 0` before the start) match this code path:

1. `open_metadata` -> `inspect_metadata`: copy `meta.redb` into a private temp file in `state/`
   (reads 1x file, writes 1x file: "written exactly the file size once"), then
   `Database::builder().set_check_integrity_on_open(true)` on the copy: redb rebuilds the allocator
   state by scanning the copy (about 1x file in our measurements, rchar about 2.2x file in total
   with the copy).
2. `MetaDb::open(path)` on the real file: if it was not closed cleanly, redb repairs it, again
   scanning it (about +1.1x file in our measurements).

So a start after a kill reads about 3.3x the file (our rchar at 3.25 GB: about 10.5 GiB), the same
order as the observation. Nothing was logged because none of this had a log line, and
`ingest.prom` is only written after the open.

## 3. What changed

| area | change |
| --- | --- |
| `argus-obs` `shutdown` | process-wide request flag (`request`/`requested`, one atomic store), `watch(bound)` supervisor thread, `OpenGuard`. Config key `shutdown_seconds` (default 45). |
| `argus` `signals.rs` | SIGTERM/SIGINT handler (async-signal-safe: only `shutdown::request()`), installed for `ingest` only. |
| `argus-ingest` `run` | `shutdown::requested()` is checked at the top of every loop iteration (a batch boundary). `stop()` drops the live receiver, writes metrics, calls `Writer::close`, logs `shutdown_started` / `shutdown_finished`. Safe mode waits with a timer instead of `park()` so a stop exits 0 (latch kept). `--once` stopped early exits non-zero. |
| `argus-panoptes` `Writer::close` | drops the Tantivy writer and reader, then `MetaDb::close` (redb `Database::close`, which records the allocator state and the clean-shutdown header), then the data directory lock. Test checkpoint `shutdown_close` (debug builds). |
| `argus-meta` | `MetaDb::open_observed` (redb `set_repair_callback`) and `MetaDb::close`. |
| `argus-panoptes` `open.rs` | the visible open (below). |
| scripts | `night.sh`: `stop_grace=60`, budget ends 65 s before the cutoff, a start after 04:59 JST is refused, final `dc stop -t 60 ingest`, a "still starting, last phase" line every 30 s while waiting for the source. `measure.sh`, `capacity.sh`: `-t 60` for ingest. |
| compose | `stop_grace_period: 60s` in `deploy/compose.yaml` and `deploy/measure/compose.yaml`. |
| docs | `docs/runbook.md` section "Stopping, upgrading and starting ingest". |

### Visible open (log phases, fixed fields only, never keys or values)

`meta_open_started` (file_bytes) -> `meta_validate_started` -> `meta_validate_finished`
(duration_ms) -> [`meta_repair_started`, `meta_repair_progress` at 0.6 and 0.9] ->
`meta_open_finished` (repaired, duration_ms, validate_ms, open_ms); `meta_open_progress` every 10 s
(stage `validate`/`open`, repair, repair_progress, elapsed_seconds, read_mib); `meta_open_failed`.
redb 4.6.0 has a repair callback but it fires only at the stage boundaries (0.0, 0.6, 0.9; 0.3 only
for a corrupted primary), so the timer is what bounds the silence. Metrics:
`argus_meta_open_seconds`, `argus_meta_validate_seconds`, `argus_meta_repairs_total`.
Debug-only test hooks: `ARGUS_TEST_META_OPEN_DELAY_MS`, `ARGUS_TEST_META_OPEN_TICK_MS`.

### Stopping during the open

A stop request during the metadata open exits 0 at once (`shutdown_during_meta_open`) instead of
waiting for the open. This is as safe as the kill the open is recovering from: until its final
commit the repair only reads and rebuilds allocator state in memory, and redb makes that commit
crash-safe. It does not go through the safe-mode path: nothing writes `SAFE_MODE` (test:
`sigterm_during_a_repair_exits_without_the_safety_latch_and_loses_nothing`).

## 4. Safety contracts kept

- **No partial commit.** The stop check is at the top of the loop; a batch that is being built is
  committed by the normal single-writer path or not started. Events still in the channel are not
  committed and their positions did not advance, so they are fetched again (same as after a kill).
- **Spool fence.** The spool position is advanced only with the commit that contains the events; an
  unfinished spool file keeps its committed byte offset (test:
  `sigterm_with_spool_pending_keeps_the_spool_position_fence` checks the offset equals the committed
  documents and the rest drains afterwards with no duplicates).
- **Reconcile windows (C16, progress across restarts).** Dropping the receiver makes every worker's
  `output.is_closed()` true, and since the shutdown bounds work every relay step and writer request also ends on the
  stop request itself: the window in flight returns `Incomplete("shutdown")` (any result of a step
  that ends while a stop is requested maps to it; it is not `monthly_window_completed`), and the
  sweep ends as cancelled with no final flush (or the flush fails), so `SweepReport.generation` is `None` and neither `run_monthly` nor the recovery path
  writes a checkpoint or marks the source ready. Tests: e2e
  `sigterm_during_a_recovery_window_leaves_it_incomplete_and_resumable` and
  `sigterm_during_a_monthly_window_keeps_the_checkpoint_and_resumes` (the persisted checkpoint is
  byte-identical after the stop, the held window is not `monthly_window_completed`, no
  `reconcile_finished`, and after a restart the run completes and the missing event is recovered).
- **Startup fence, kind 5 bootstrap, C5(c).** Untouched; the stop does not run before
  `writer_ready` except through the open path above.
- **Durability of every earlier commit** is unchanged (journal + Tantivy + publish at each commit);
  `close` flushes nothing because nothing is pending.

## 5. Tests (written first; failing on an earlier revision)

All new tests drive the real binary with signals. They were run against an earlier revision plus only the test
files and the `libc` dev dependency, before any implementation:

| test | on an earlier revision | now |
| --- | --- | --- |
| `sigterm_and_sigint_stop_ingest_cleanly_and_the_next_open_needs_no_repair` | FAILED: exit status `None` (killed by SIGTERM), expected `Some(0)` | ok |
| `sigkill_forces_a_repair_on_the_next_open_and_logs_the_open_phases` (control) | FAILED: no `meta_open_*` phases | ok |
| `sigterm_in_safe_mode_exits_zero` | FAILED: `None` | ok |
| `sigterm_with_spool_pending_keeps_the_spool_position_fence` | FAILED: `None` | ok |
| `a_shutdown_that_exceeds_the_bound_exits_nonzero_with_a_fixed_reason` | FAILED (timed out waiting for ingest) | ok |
| `sigterm_during_a_repair_exits_without_the_safety_latch_and_loses_nothing` | FAILED (timed out) | ok |
| `a_long_open_logs_bounded_progress_lines` | FAILED (no progress lines) | ok |
| `a_one_shot_run_stopped_during_its_open_or_its_drain_exits_nonzero` (added after a review pass; mutation-checked, not run on an earlier revision) | n/a | ok |
| e2e `sigterm_during_a_recovery_window_leaves_it_incomplete_and_resumable` | FAILED: `None` vs `Some(0)` | ok |
| e2e `sigterm_during_a_monthly_window_keeps_the_checkpoint_and_resumes` | FAILED: `None` vs `Some(0)` | ok |
| `tests/night-stop.sh` (in `just check` as `check-night`) | FAILED: `ingest stop does not use -t 60: ... stop -t 0 ingest` | ok |

The raw outputs of the baseline (an earlier revision + tests only) and after runs are not included in the public release. The first run of the
monthly e2e after the implementation failed in the test's own driver (the manual test clock was not
advanced between windows after the restart); the product assertions before that point had passed.
The driver was fixed in the test only.
`tests/night-stop.sh` runs the real `night.sh` against stub `docker`/`date`/`sleep`/`timeout` with
a fake clock and checks: the ingest stop uses `-t 60`; it starts at least 60 s + 5 s before the
cutoff in a night that runs out of budget; no step may run into the last 60 s; a start with less
than 70 s left is refused; a start with enough time ends with the graceful stop before the cutoff;
`measure.sh` and `capacity.sh` have no `stop -t 0 ... ingest`. Mutation checks (no budget reserve; no
start guard) make it fail.

Measurement helpers (ignored tests, not part of the gate): `crates/argus-meta/tests/inflate.rs`
(synthetic `source_receipt` rows), `tests/s2a.rs::write_fixture_events`.

## 6. Measurements

Method: release binaries of an earlier revision (before) and this branch (after). Base data: the 200 000-event
evaluation corpus ingested with `argus backfill` + `argus ingest --once` (287 MB data directory,
6.3 MB `meta.redb`), then `meta.redb` inflated to 3.25 GB with 7 million synthetic `source_receipt`
rows (random keys, real encoding; header, journal and identity untouched). Each start: file pages
dropped from the page cache first (`dd iflag=nocache`), 300 new signed events backfilled into the
spool, live `argus ingest`, wait for `writer_ready`, wait until the spool is consumed (so the process
has committed), then stop. The machine has 30 GB RAM and a fast disk, so these are CPU/cache-warm
times; use `read_mib` (bytes read) to scale to a slow disk.

| start | before (an earlier revision) | after |
| --- | --- | --- |
| after a clean exit (`--once`) | 39.0 s | 41.9 s (validate 41.8 s, open 0.001 s, no repair) |
| after SIGTERM | 85.5 s (SIGTERM kills the process; repair) | **42.1 s, no repair** (stop took 0.1 s, exit 0) |
| after SIGKILL (clean open, commits, kill) | not separately reproduced (see below) | **83.2 s: validate 44.3 s + repair 38.9 s** |

Bytes read (`read_mib` in the progress lines, 3.25 GB file): validation about 6.4-6.9 GiB
(2.1x the file, of which 1x is the copy); the repair adds about 3.7-3.8 GiB (1.1x). Totals: clean
start about 2.2x the file, start after a kill about 3.3x. On a slower disk these
ratios mean minutes for a clean start and more after a kill, plus writing the file once for the copy. Graceful stop saves about a third; it does not make a start
fast. The log now shows which of these it is doing.

Observation, not explained: in the before run, three starts that followed a process that had itself
repaired on open did not repair again after SIGTERM/SIGKILL (46.4 s, 33.8 s). Only a start after
"clean open, commits, kill" repaired (85.5 s before, 83.2 s after). redb's allocator-state logic
decides this; I did not investigate it. Do not assume a particular next start.

Graceful stop time: 0.1 s (idle, 200 documents). The bound is for the worst case (a batch in
flight, a slow disk, a close that has to write the allocator state).

## 7. Other subcommands and services

- `backfill` (CLI and `--source`) holds no redb (`just check-backfill-deps` enforces it) and
  publishes its spool file by atomic rename of a `.tmp` staging file, so the default SIGTERM action
  is safe (`kill9_backfill_does_not_publish_partial_file`). It got no handler. `night.sh` keeps
  `docker stop -t 0` for the backfill job.
- `serve` was unchanged in the first part of this task and is now handled: see section 11.
- `ingest --once` (the `drain` service) and the restore runs (`--restore-meta`,
  `--accept-meta-loss`): install the same handlers. Stopped before the drain is finished they close
  cleanly and exit 1; stopped during the open they exit 1 at once (a restore interrupted there
  must not look finished). Test: `a_one_shot_run_stopped_during_its_open_or_its_drain_exits_nonzero`
  (fails if the status is forced to 0).

## 8. Verification

All run from this worktree with `TMPDIR` inside it and `cargo-deny` on `PATH`
(raw logs not included in the public release):

| gate | result |
| --- | --- |
| `just check` (fmt, shfmt/ruff/taplo, `check-night`, clippy `-D warnings`, `cargo test --workspace`, `cargo deny`) x3 | 3 of 3 exit 0 (160 s, 139 s, 138 s) |
| `just check-data` | exit 0 (200 000-event corpus: indexed 199 987, 200 commits) |
| `just check-strfry` | exit 0 |
| `just e2e` (once) | 117 passed, 0 failed (972 s), including the two new SIGTERM tests |
| `just check-node-format` (compose YAML, oxfmt/oxlint) | passed after `just web-install` (Node 24.22.3); `just check-all` was not run: nothing under `web/` or Node code changed |

Notes: the first e2e attempt failed in setup only (`npm` shim without a Node version; then
`ARGUS_E2E_TMPDIR` inside the worktree makes the relay control socket path exceed `SUN_LEN`), so the
final run used Node 24 via `mise exec` and the default `/var/tmp` for the small e2e files.
The raw outputs of the before/after runs and the measurements are not included in the public release.
`Cargo.lock` gains one line (`libc` as a dependency of `argus`; the version is already locked and
already used by `argus-serve`).

## 9. Uncertainties and decisions needed

- **Decided (D45), implemented in section 10**: the per-start validation copy is skipped when a
  clean close is proven. The residual risk is stated there (a damaged data page in a cleanly closed
  file passes the fast start until the scheduled or by-hand check finds it).
- Exit code for a stop: 0 on a clean stop, during the open and in safe mode (long-running ingest);
  1 on `shutdown_timeout`; 1 for an interrupted `--once` or restore run. Say if you want different
  codes.
- The daily export (`Writer::backup`) and a long `maintain` pass are not interruptible; if one is
  running when the signal arrives the bound (45 s) decides (exit 1, equivalent to a kill). Not
  measured on a production-size export.
- Exit codes were confirmed by the maintainer: 0 for a clean stop, 1 when the bound is exceeded, 1 for
  an interrupted one-shot or restore run. Bounds: 45 s (ingest), 20 s (serve); grace 60 s / 30 s.
- Docker: `init: true` (tini) forwards SIGTERM to `argus`; the entrypoint ends in `exec`. Not
  exercised with a real container in this task (only the compose text and the script were changed;
  `just e2e` runs strfry containers, not the ingest image).
- Timings are on a fast machine with a synthetic (but real-encoding) file; the ratios are
  reliable, absolute times on another machine are an extrapolation from bytes read.

## 10. D45: the fast path for a cleanly closed metadata file, and the scheduled full check

the maintainer decision D45 replaced the every-start full integrity check. Code: `crates/argus-panoptes/src/open.rs`
(the fast path and its fallback), `meta_check.rs` (record, scheduler, check), `argus-meta`
(`cleanly_closed`, `open_without_repair`), `argus meta-check`, `just meta-check`.

### 10.1 What a start does now

Fast path, only when a clean close can be proven: `state/meta-check.json` parses, records no failure
and names this file's inode; the file is a regular, singly linked file; `redb::ReadOnlyDatabase::open`
accepts it (it never writes and refuses a file that was not closed cleanly); the real open with
`set_repair_callback(|s| s.abort())` succeeds (a repair would be refused, not run); identity and
journal continuity pass on the live snapshot. Log: `meta_validate_skipped`, `reason: clean_close`.

Fallback is today's path unchanged (copy, full check on the copy, then the real open, which may
repair), with `meta_validate_fallback` and a fixed reason: `state_missing`, `state_invalid`,
`state_unreadable`, `check_failed`, `file_replaced`, `unusual_file`, `unclean_close`,
`clean_flag_unreadable`, `open_failed`, `pending_check_failed`. `--restore-meta` and
`--accept-meta-loss` always take it. Corruption is found there and enters safe mode; the original is
never repaired in place before the copy passed (S2a G1 intact). A full path that passes records a
success, so the following start is fast. The first start after this upgrade has no record and takes
the full path once.

### 10.2 The scheduled check (and why a failure does not stop a running service)

- Cadence `meta_check_hours` (20), window `meta_check_window_utc` ([17, 20], the monthly night),
  `meta_check_after_seconds` (1800). Evaluated about once a second between batches.
- The writer thread is the file's only committer, so between batches it is quiescent: it copies
  `meta.redb` to an unnamed file next to it in 8 MiB chunks (a shutdown request is seen within a
  chunk; copy I/O at the lowest best-effort priority; abandoned after 15 min as `copy_too_slow`),
  refreshing `ingest.prom` every 5 s so that `ArgusIngestStopped` (which watches its mtime, 180 s)
  does not fire. Then a background thread at the **idle** I/O class runs redb's full check on the
  copy while ingest continues. A copy under a live writer is never taken from another thread.
  Skipped, with a fixed reason and no effect on the last-success time: `disk_space` (free space
  below the file size), `copy_failed`.
- Records: `meta-check.json` (last success, failed marker with a fixed reason, inode); metrics
  `argus_meta_check_last_success_timestamp_seconds`, `argus_meta_check_failed`,
  `argus_meta_check_seconds`, `argus_meta_check_runs_total{result}`.
- **Failure handling, and the choice made.** A failed check records the failure, logs
  `meta_check_finished` `result: failed` with a fixed reason (`integrity_failed`, `read_failed`),
  raises `ArgusMetaIntegrityCheckFailed`, and sends the next start to the full path. It does **not**
  switch a running ingest to safe mode. The S2a contract latches safe mode at start, to stop
  publishing from a store that cannot be trusted; it does not require it mid-run (the latch is
  evaluated in `Writer::open`). The running writer has been committing durably through redb, the
  check is of a copy that may have been taken at the moment of a read error, and stopping the live
  stream on a signal that can be transient would turn a monitoring result into an outage. The alert
  and the forced full path at the next start get the same safety at the point where S2a defines it.
  If the owner prefers a hard stop (SIGTERM-and-latch) on failure it is a few lines in
  `Scheduler::poll`.
- Alerts (`deploy/alloy/alerts.yaml`, 16 rules now): `ArgusMetaIntegrityCheckFailed` (fires on
  `argus_meta_check_failed == 1`) and `ArgusMetaIntegrityCheckStale` (last success older than
  3 days, for 30 m). `deploy/alloy/meta-check-alerts.test.yaml`: positive and negative; the stale
  and failed rules were mutation-checked (threshold 3 d -> 4 d, `== 1` -> `== 2`: both fail the
  test).

### 10.3 Before an upgrade

`just meta-check` stops ingest (60 s grace) and runs `argus meta-check` in a one-off container:
a full check on a copy, never touching the original, refusing (`in_use`) if a writer still has the
file, recording its result in `meta-check.json`, exit 1 on failure. The runbook's upgrade procedure
requires it and says to stop if it fails ("Stopping, upgrading and starting ingest", and "When the
integrity check fails").

### 10.4 Tests (written first; before the fix 8 failed, 2 passed as regression guards)

raw logs not included in the public release. All drive the real binary.

| test | covers |
| --- | --- |
| `a_clean_stop_lets_the_next_start_skip_the_copy_and_the_full_check` | SIGTERM, next start: `meta_validate_skipped`/`clean_close`, no copy, no repair; repeatable |
| `a_kill_makes_the_next_start_copy_check_and_repair_then_the_one_after_is_fast` | kill: copy, check, repair; then fast |
| `a_corrupted_clean_file_falls_back_and_enters_safe_mode` | garbage, truncated, flipped header: fallback, safe mode |
| `a_clean_close_that_cannot_be_proven_keeps_the_copy_path` | record missing / garbage / empty / failed marker / replaced file / symlinked file: copy path |
| `restore_and_accept_loss_always_use_the_copy_path` | recovery runs |
| `the_scheduled_check_runs_on_a_copy_records_its_time_and_keeps_ingest_running` | time recorded, metrics, no leftover copy, not due again, next start fast |
| `the_scheduled_check_reports_a_corrupted_copy_and_the_next_start_falls_back` | file damaged under a running writer: failed marker, metric, log, no safe mode while running, next start falls back and latches |
| `the_scheduled_check_skips_with_a_reason_when_the_disk_is_too_full_and_in_a_shutdown` | `disk_space` skip, last success unchanged |
| `the_meta_check_command_checks_a_copy_and_records_success_or_failure` | CLI success and failure, original byte-identical |
| `the_meta_check_command_refuses_to_run_against_a_live_writer` | `in_use` |
| promtool `meta-check-alerts.test.yaml` | positive and negative for both rules; failed on the rules before the fix |

Mutation checks (each made the named tests fail, then reverted): the record check ignored (4 fail);
the repair allowed on the fast path (the kill test fails); the failure not recorded (2 fail).

### 10.5 Measurements (3.25 GB file, 7 million synthetic receipts, page cache dropped before each start)

Release build of this branch taken before the read-only-snapshot reordering and the 1 s poll throttle of the later review fixes (neither changes the bytes read; the fast path now reads the journal tables through a read-only snapshot before the writable open, which costs milliseconds). The raw logs are not included in the public release.

| start | time to `writer_ready` | bytes read / written |
| --- | --- | --- |
| first start after upgrade (no record: full path, `file_replaced`) | validate 31.4 s | n/a (`--once`) |
| after SIGTERM (fast path), twice | **0.077 s, 0.076 s** (`meta_open_finished` 2 ms) | 0 GiB read |
| fast start, then SIGKILL | 0.079 s | 0 |
| after that kill (fallback `unclean_close`) | **43.6 s** (validate 27.6 s + repair 16.0 s) | 10.36 GiB read, 3.02 GiB written |
| again after the repair-open and a kill | 40.9 s (validate 25.8 s + repair 15.1 s) | 10.36 GiB / 3.02 GiB |
| `argus meta-check` (stopped store) | 41.1 s | 6.69 GiB read (2.06x file), 3.02 GiB written (1x) |
| scheduled check in a live ingest | copy (writer paused) **9.0 s**, check of the copy 25.9 s in the background, 34.9 s total | 6.69 GiB read, 3.02 GiB written |

The same 300-event spool file backfilled after `meta_check_copied` was committed (generation 200 ->
201) before `meta_check_finished`: ingest runs during the check; it is paused only for the copy.
Absolute times differ between runs on this machine (the earlier section 6 run saw 83 s after a
kill, this one 41-44 s for the same sequence of operations; the first `--once` took 84 s while the
freshly inflated file was not yet in a steady state). **Bytes are the stable quantity**: the kill
path reads about 3.2x the file, the check about 2.06x plus a 1x copy.

Scaling (arithmetic on the bytes, not a measurement): a start after SIGTERM is still milliseconds.
A start after a kill reads about 3.2x the file and writes about 1x. The scheduled check reads about
2.06x the file plus the 1x copy; the copy (reading and writing 1x the file) pauses ingest for the
time the disk needs for that, which on a slow disk and a file of several GB is minutes. That pause is within the 180 s metrics mtime budget only because the copy refreshes
`ingest.prom` every 5 s; it still delays commits and fills the relay channel, which is why the
check runs in the night window, is abandoned after 15 min, and is skipped when disk space is short.
If a pause of that length is not acceptable at 02:00-05:00 JST, run the check by hand with ingest
stopped (`just meta-check`, which the upgrade procedure does anyway) and set `meta_check_hours` high.

### 10.6 Residual risks (stated plainly)

- A cleanly closed file with a damaged data page passes the fast start. The first thing to read it
  fails at that time; the scheduled check finds it within about a day. Page checksums are checked
  when pages are read.
- The scheduled check's copy of a file under a running writer is crash-consistent (the same image a
  kill leaves), and redb repairs the copy before the check, so the check validates "what a kill
  would recover", not the live in-memory state.
- If `meta-check.json` is deleted by an operator the next start is slow once (safe direction).
- After a repair-open, a later kill did not always force another repair in the earlier run
  (unexplained, redb's allocator logic); with D45 this no longer affects correctness, only time.

## 11. Serve graceful shutdown

Needed before the S3R launch (restart and deploy without cutting clients off).

- On SIGTERM or SIGINT serve closes the 8080 and 8081 listeners at once (the metrics listener stays
  for a last scrape). Connections that have not sent a request are closed after 0.5 s; in-flight
  HTTP requests finish (the existing 20 s cap per request still applies).
- Every WebSocket is closed with code **1001** and the fixed reason `server shutting down`, with no
  per-subscription CLOSED (the D37 lifetime close, reused: `ReadEnd::Shutdown` next to
  `ReadEnd::Lifetime`), so clients resubscribe. `argus_serve_ws_shutdown_closed_total`.
- A drain counter (`drain.rs`: a guard per accepted connection and per session, created before the
  handoff so there is no gap) is awaited for `serve.shutdown_seconds` (default 20). Done: log
  `shutdown_finished`, exit 0. Not done: `shutdown_timeout` with `reason: bound_exceeded` and the
  count still active, exit 1; the runtime is then torn down with `shutdown_timeout(1 s)` so a stuck
  blocking task cannot hold the process.
- Contracts kept: the port split and the limits, live opt-in, O1, C10 accounting (a closed session
  releases its slots through the existing `expire`), CSP/static delivery, XFF, log privacy (the new
  logs carry counts and fixed words only). No handler on the metrics, generation or live tasks.
- Compose: `stop_grace_period: 30s` for `serve` in `deploy/compose.yaml` and
  `deploy/measure/compose.yaml`; `serve.shutdown_seconds = 20` in `deploy/argus.toml`.
- Runbook: "Serve: restart and deploy", with what clients see.

Tests (written first; on the tree without the change the unit tests do not compile and the three
process tests fail: raw logs not included in the public release):

| test | covers |
| --- | --- |
| `s3r_shutdown_lets_an_in_flight_http_request_finish_and_refuses_new_connections` | a request held at the handoff gate completes with 200 while both ports refuse new connections; the drain waits for it |
| `s3r_shutdown_closes_every_websocket_with_1001_and_never_sends_closed` | 4 sockets (6 subscriptions): each gets a bare 1001 close, nothing else; slots released; counter 4 |
| `s3r_shutdown_is_not_held_up_by_idle_connections` | idle HTTP and WS-port connections do not delay the drain |
| `s3r_shutdown_beyond_the_bound_reports_a_fixed_reason_and_an_error` | a stuck request: error after the bound |
| `crates/argus/tests/serve_shutdown.rs` (3) | the real binary: SIGTERM and SIGINT give 1001 to 3 clients and exit 0; idle serve exits fast; a task that outlives a 1 s bound gives exit 1 with `shutdown_timeout` (debug hook `ARGUS_TEST_SERVE_STUCK`) |
| e2e `s3r_serve_restart_closes_with_1001_and_simple_pool_resubscribes_on_the_new_serve` | a real nostr-tools `SimplePool` against serve in Docker: serve stopped with SIGTERM (exit 0), restarted on the same ports, the client sees close 1001 `server shutting down`, no CLOSED, reconnects, replays its REQ and receives a new event |

Limits of this: the bound is 20 s and an HTTP request may take up to 20 s on its own, so a request
that starts just before the signal can reach the bound (exit 1). Docker was exercised only through
the e2e container (tini is not in that path); `docker stop` forwards SIGTERM to PID 1 and serve
installs its own handler.

## 12. Verification of this follow-up

All run from this worktree with `TMPDIR` inside it and `cargo-deny` on `PATH`
(raw logs not included in the public release):

| gate | result |
| --- | --- |
| `just check` x3 | 3 of 3 exit 0 (141 s, 138 s, 135 s) |
| `just check-s3r` (Node 24) | exit 0 (445 s) |
| `just check-data` | exit 0 (117 s) |
| `just check-strfry` | exit 0 |
| `just e2e` (once) | exit 0, 118 passed, 0 failed (978 s), including `s3r_serve_restart_closes_with_1001_and_simple_pool_resubscribes_on_the_new_serve` |
| promtool (`prom/prometheus` image) | `check rules`: 16 internal and 5 public rules; `test rules`: `live-alerts`, `subscription-alerts`, `meta-check-alerts` all SUCCESS |
| `just check-node-format` (after `just web-install`, Node 24.22.3) | exit 0 |
| `just check-all` | not run: nothing under `web/` changed |

Two real findings during verification, both fixed before the numbers above:

- The existing S2a test `foreign_metadata_hash_is_unchanged_on_rejection_and_archival` failed on the first
  `just check`. A foreign redb file copied over `meta.redb` in place keeps the inode, so the record
  covered it, and the writable open of a clean foreign file rewrote its header before the identity
  check rejected it. Fix: the identity and the journal are now checked on a read-only snapshot
  (`MetaDb::read_only_snapshot`) before anything is written; the writable open comes last. The test
  was not loosened.
- clippy (`unnecessary_cast`) and an unused import, fixed.

Mutation checks and the first-run failures are in the earlier sections. Not done: a real
`docker stop` against the production image (compose text and the e2e container were exercised, not
the deployed image); monitoring-side confirmation of the new alert rules in Mimir.

## 13. Rework 1 after the review gate (D46)

Source: the review gate (CHANGES_REQUIRED). For each finding the test was written
first and run on the reviewed revision with test-only hooks added (no behaviour change: `ARGUS_TEST_GATE`,
`ARGUS_TEST_META_STATE_FAIL_AFTER`, `ARGUS_TEST_SERVE_STARTUP_DELAY_MS`;
raw logs not included in the public release), then the fix. Acceptance logs:
raw logs not included in the public release.

### 13.1 Finding -> test -> failure before the fix

| finding | test (tests/s2a.rs unless noted) | on an earlier revision | fix |
| --- | --- | --- | --- |
| 1 writable open on another file than the validated one | `a_file_swapped_in_after_the_snapshot_is_neither_written_nor_adopted` (foreign file and symlink swapped in between the snapshot and the writable open, via the `meta_after_snapshot` gate) | exit 0: the foreign store was adopted ("rejected, not adopted", left `Some(0)`, right `Some(1)`) | `PinnedFile` (argus-meta): one descriptor for the record check, the read-only snapshot, the copy and the writable open (both reopened through `/proc/self/fd`, never the path); `named_by(path)` after the writable open must say `Same`; otherwise the open is dropped and the start takes the copy path (`file_replaced`), which rejects the foreign store from a copy. The foreign file is never written (hash checked) |
| 1 hard link | `a_hard_link_added_after_the_snapshot_sends_the_start_to_the_copy_path` | no `meta_validate_fallback` (fast path accepted a file that is no longer a plain single-link file) | `named_by` is strict on the fast path: `unusual_file` |
| 1 result attached to the replacement | `a_full_check_is_recorded_for_the_file_it_copied_not_for_its_replacement` (replaces the file during the check via the `meta_check_copied` gate) | next start took the fast path (the record was attached to the new inode) | the record's inode is the pinned file's, taken before the copy; next start: `file_replaced` |
| 1 foreign file copied in place | existing `foreign_metadata_hash_is_unchanged_on_rejection_and_archival` (unchanged, passes) | passes (the replacement was already present at the start) | snapshot checks before any write stay |
| 2 no lock | `the_meta_check_refuses_while_the_data_directory_lock_is_held` (`flock` on `.ingest.lock`) | exit 0 (left `Some(0)`, right `Some(1)`) | `check_stopped_store` takes `.ingest.lock` first and holds it to the end; `reason":"locked"`, exit 1 |
| 2 lock not held through the check | `the_meta_check_keeps_the_lock_from_the_copy_to_the_published_record` (`ingest --once` started while the check is gated) | `ingest --once` started and ran beside the check | same lock; the writer's `try_lock` fails |
| 2 redb probe kept | `the_redb_probe_still_guards_against_a_process_outside_the_lock_protocol` | new guard test (passes with the probe in place) | probe kept; `in_use` |
| 3 writer pause for a copy | `ingest_has_no_in_process_integrity_check` (the retired `meta_check_*` settings are rejected; a live ingest with a stale record never logs `meta_check_started`/`meta_check_copied`) | the retired setting was accepted (and the scheduler ran) | the in-process `Scheduler`, `LowIo`, `COPY_BOUND`, the three settings and `argus_meta_check_runs_total` are deleted; the only copy on the live path is the start-time validation, before the writer exists |
| 4 old proof trusted after a failed state write | `a_check_that_cannot_record_its_start_does_not_run`, `a_check_whose_final_state_write_fails_leaves_the_proof_invalidated` (`ARGUS_TEST_META_STATE_FAIL_AFTER`) | exit 0, old success still trusted, next start fast | `invalidate()` writes the failed marker (`check_incomplete`) and fsyncs it **before** the copy; if it cannot, the check does not run (`state_unwritable`); a passed check whose result cannot be recorded is a failure and leaves the marker; `argus_meta_check_failed` follows the marker |
| 4 finishing around SIGTERM | `a_check_stopped_by_sigterm_leaves_no_old_success_trusted` | `failed` was false: the old success stayed | the marker already exists when the process dies; next start `meta_validate_fallback`/`check_failed` |
| 5 immediate exit after the writable handle | `a_signal_during_the_writable_open_of_a_clean_file_closes_it_cleanly` (clean file and file after a kill; signal at the `meta_after_writable_open` gate) | the process exited at once (guard `process::exit(0)`), the next start was not fast | `OpenGuard::exit_allowed(false)` before the writable handle; allowed again only inside the repair callback. The stop then closes the database in the normal watchdog bound |
| 6 serve registers signals late | `serve_shutdown.rs::a_signal_right_after_the_readiness_line_is_handled_gracefully` (SIGTERM and SIGINT, held between the readiness line and the first poll with `ARGUS_TEST_SERVE_STARTUP_DELAY_MS`) | killed by the signal (`ExitStatus(unix_wait_status(15))`, no exit code) | `Signals::register()` runs first in `run_server`, before any bind or readiness line |
| minor: clean restart after a failure | `a_failed_check_sends_the_next_clean_start_to_the_copy_path_with_a_fixed_reason` (meta-check on a damaged clean file, then a clean start) | exit 101: redb **panicked** inside `ReadOnlyDatabase::open` during `meta-check` and nothing was recorded | `guarded()` turns a redb panic into `Error::Corrupt` in the read-only probe, the snapshot, the writable open and the copy validation; test also covers `check_failed` |
| minor (same cause, start path) | `a_corrupted_clean_file_falls_back_and_enters_safe_mode` (new case "pages") | not run on an earlier revision; same redb function as the meta-check panic above (`ReadOnlyDatabase::new`) | the snapshot is guarded, so the start falls back and enters safe mode |
| minor: shutdown during a check | `a_check_stopped_by_sigterm_...` (above) | see above | see above |
| minor: serve close metric | `s3r_shutdown_closes_every_websocket_with_1001_and_never_sends_closed` now asserts `argus_serve_ws_shutdown_close_sent_total` 4 and `..._close_failed_total` 0 | metric absent (`None`) | counted by outcome of the close send; the old name is gone |
| minor: kind 5 fence stop | e2e `sigterm_while_the_kind5_startup_fence_holds_keeps_the_spool_and_the_fence` | coverage test: no behaviour change was needed (see the e2e result) | runbook states the 30-day recovery limit |
| minor: `--once` exit note | runbook text | wrong ("exit non-zero ... before the spool is drained" for all one-shot runs) | corrected |

Two existing-test changes, both because of D46 and neither a loosening:

- The three tests of the in-process scheduled check
  (`the_scheduled_check_*`) were deleted with the scheduler (D46).
- `the_meta_check_command_refuses_to_run_against_a_live_writer` expected `reason":"in_use"`; a live
  writer holds the data directory lock, which the check now takes first, so the reason is the more
  specific `locked`. The `in_use` guard has its own test (above).

A finding of its own: redb **panics** on some damaged files instead of returning an error
(`unreachable code` in `btree.rs` from `ReadOnlyDatabase::new`). That crashed `meta-check` with 101 and
recorded nothing, and the same call is on the start path. It is caught and reported as corruption now.

### 13.2 D46 and the weekly maintenance step

- The full integrity check runs only against a stopped store: `just meta-check` before every
  upgrade or restart, and `deploy/maintenance/weekly-meta-check.sh` (`just maintenance-meta-check`)
  in the night window, which stops ingest (`-t 60`), runs `meta-check`, and starts ingest again. It
  starts at the beginning of the monthly night window (`monthly_night_utc`, no extra window) and
  not later than 90 minutes before its end; the graceful stop keeps the monthly checkpoint (the
  existing e2e `sigterm_during_a_monthly_window_keeps_the_checkpoint_and_resumes`).
- Metrics from the script (`argus_maintenance_meta_check_*`, textfile, counters kept in
  `maintenance/meta-check.state`) and alerts (`ArgusMaintenanceMetaCheckFailed`,
  `ArgusMaintenanceMetaCheckMissed`; the record's stale alert now 8 days) with promtool positive and
  negative tests. `ArgusIngestStopped`, `ArgusLastEventOld` and `ArgusReaderOld` are held back
  while a step is in progress, for at most 30 minutes.
- Script tests: `tests/maintenance-meta-check.sh` (`just check-maintenance`, part of `just check`)
  runs the real script against stub `docker`/`date`/`sleep` on a fake clock: order stop, check,
  start; `-t 60`; failure and "ingest did not come back" counted and ingest started again; an
  interrupted step; the window edges and the margin; ingest not running.
- Live-search delay in the step (runbook): about 1 minute at 3.25 GB (measured); in general
  **3.06 x file size / disk throughput plus the stop and start** (arithmetic, not measured).
  `serve` keeps answering from the last generation; ingest catches up by reconnect recovery.

### 13.3 Mutation checks (promtool)

| mutation of `deploy/alloy/alerts.yaml` | result |
| --- | --- |
| stale threshold 8 d -> 7 d | `meta-check-alerts.test.yaml` FAILED (`ArgusMetaIntegrityCheckStale` at 7d23h40m) |
| the maintenance hold-back disabled | FAILED (`ArgusIngestStopped` at 20m fired while a step was in progress) |
| `ArgusMaintenanceMetaCheckFailed` on `last_result == 1` | FAILED (`ArgusMaintenanceMetaCheckFailed` at 1m) |

### 13.4 Verification

Run from this worktree (`TMPDIR` inside it, `cargo-deny` on `PATH`); logs in
raw logs not included in the public release:

| gate | result |
| --- | --- |
| `just check` x3 | 3 of 3 exit 0 (148 s, 147 s, 151 s); includes fmt, clippy, all Rust tests, `check-night`, `check-maintenance`, cargo-deny |
| `just check-s3r` (Node 24) | exit 0 (461 s) |
| `just check-data` | exit 0 (118 s) |
| `just check-strfry` | exit 0 |
| `just e2e` (once) | exit 0, 119 passed, 0 failed (1027 s), including the new `sigterm_while_the_kind5_startup_fence_holds_keeps_the_spool_and_the_fence` and `s3r_serve_restart_closes_with_1001_and_simple_pool_resubscribes_on_the_new_serve` |
| promtool (`prom/prometheus` image) | `check rules`: 18 internal and 5 public rules; `test rules`: `live-alerts`, `subscription-alerts`, `meta-check-alerts` all SUCCESS |
| `just check-node-format` (after `just web-install`) | exit 0 |

Not done: a real `docker stop` against the production image; ingestion of the new rules by Mimir;
the weekly script was exercised against stub `docker` only, not a real compose stack; the
step time at larger sizes is arithmetic, not a measurement. The kind 5 fence e2e passes on the unchanged
behaviour (it is a coverage test; it was not run against an earlier revision). The new "pages" start-path case
was not run against an earlier revision (the same redb call panicked in `meta-check` there).

## 14. Round 3 after the review re-check (owner approved)

Source: the second review gate (CHANGES_REQUIRED). First `main` (an earlier revision, malformed
event isolation) was merged into the branch (an earlier revision; no conflicts, the malformed writer action
`record_malformed`, the `reconcile_removal` guard and the shutdown changes are all present). Each
point below has its test written first and run on the merged tree with only test hooks added (a
comma-separated `ARGUS_TEST_GATE` and one `meta_rejected` gate; no behaviour change):
raw logs not included in the public release. Acceptance logs:
raw logs not included in the public release.

| point | test | on an earlier revision (merged) | fix |
| --- | --- | --- | --- |
| 1 linked file, interrupted check | `a_check_interrupted_with_a_hard_link_present_leaves_no_old_success_trusted` (link present, SIGTERM at the `meta_check_copied` gate, link removed) | `failed` was false: the old record survived and the next start took the fast path | `check_locked` invalidates (durable failed marker, `check_incomplete`) before copying **for every file**, not only when `plain_inode()` is some |
| 1 linked file, finished check | `a_check_of_a_hard_linked_file_refuses_and_never_keeps_or_regains_the_proof` (undamaged and damaged file, link present, then removed) | exit 0 (success on a linked file) | the linked file is still copied and checked, but a success is never recorded for it: `failed`/`unusual_file`, the marker stays after the link is gone (`has_extra_links` is judged at the end, so a replaced, unlinked file is not mistaken for a linked one) |
| 2 timer line | `tests/maintenance-units.sh` (`systemd-analyze calendar` on the real `OnCalendar`, `systemd-analyze verify` on the three units, in `just check` as part of `check-maintenance`) | the earlier revision runbook value `Sun *-*-* 17:05:00 UTC    # Monday 02:05 JST` is rejected by `systemd-analyze calendar` ("Failed to parse calendar specification"); the new test fails on exactly that line | units are checked in under `deploy/maintenance/` with the comment on its own line; the runbook installs them and runs the same two commands |
| 2 absent series | promtool `meta-check-alerts.test.yaml`: never ran (healthy collector, no maintenance series, 9 d), reboot cleared (series disappears after day 3), restored at boot (no alert) | FAILED: `ArgusMaintenanceMetaCheckMissed` did not fire at 9d / 4d2h | the rule is `stale or absent(...)` with `for: 1d` (grace for an install that has not run yet); `argus-meta-check-metrics.service` runs `weekly-meta-check.sh --restore-metrics` at boot; an install with no state starts the grace period at install time |
| 3 healthy restart counted as failed | `tests/maintenance-meta-check.sh` step 6b: the fake Compose now honours `--since` (and keeps the earlier start's readiness line in the container log); `writer_ready` logged at the container start, `up` returning 5 s later; and a run with only the old line must fail | FAIL: "a fast writer_ready must count as ready, got 1" | the boundary is taken before `up` |
| 4 rejected fast open | `a_stop_while_a_rejected_fast_open_is_leaving_does_not_dirty_the_file` (hard link appears after the snapshot; SIGTERM at the `meta_rejected` gate, which sits after the exit permission is re-enabled) | the next start was not fast (`unclean_close`): the process could exit with the database still open | `drop(db)` runs before `exit_allowed(true)` |
| 4 slow path | `a_signal_in_the_last_repair_stage_does_not_exit_immediately` (kill, then SIGTERM once redb reports stage 0.9) | exited at once (`no immediate exit once the repair is past its last stage`) | the repair callback allows an immediate exit only while `progress < 0.9`; before the writable open and after redb's last stage it is off |
| minor: shfmt | `just check` (`check-format`, shfmt 3.12.0 via `mise exec shfmt ruff taplo --`) | exit 1 on the two lines the reviewer named | formatted (`shfmt -w`) |
| minor: runbook claims | review | "nothing is lost" and "worst case" | removed; the larger-store figure is stated as arithmetic only, the catch-up time as not measured |
| minor: panic guard | `argus-meta` unit test `a_panic_while_reading_a_damaged_file_is_corruption` (the helper did not cover these reads before) | not applicable (new code path) | `guarded` also wraps the observed writable open; `pending_records` on the fast-path snapshot and the journal/identity inspection of the copy catch a panic and report `pending_check_failed` / `Corrupt`. I did not find a damaged file that panics in those reads (only the allocator-state read in `ReadOnlyDatabase::new` was reproduced), so they are covered by the guard, not by a reproducer. The default panic hook still prints its diagnostic to stderr before the panic is caught |

Also: the trailing whitespace a reviewer found in the captured logs
is stripped (`git diff --check` is clean). Not changed, as scoped: the
inode-only recheck can still be fooled by an in-place overwrite by a process outside the directory
lock protocol (round 2 note); administrative replacements must keep taking the same lock.

### 14.1 Verification

Run from this worktree (`TMPDIR` inside it; the e2e with a short `TMPDIR=/var/tmp/am`, removed
afterwards; `just check` through `mise exec shfmt ruff taplo --` so that the pinned shfmt 3.12.0
runs); logs not included in the public release:

| gate | result |
| --- | --- |
| `just check` x3 | 3 of 3 exit 0 (157 s, 149 s, 154 s); includes shfmt, fmt, clippy, all Rust tests, `check-night`, `check-maintenance` (script test and `maintenance-units.sh`), cargo-deny |
| `just check-s3r` (Node 24) | exit 0 (464 s) |
| `just check-data` | exit 0 (137 s) |
| `just check-strfry` | exit 0 |
| `just e2e` (once, on the merged tree) | exit 0, 131 passed, 0 failed (1001 s): the malformed-event group from `main` together with the shutdown tests (`sigterm_*`, the kind 5 fence stop, `s3r_serve_restart_closes_with_1001_and_simple_pool_resubscribes_on_the_new_serve`) |
| promtool (`prom/prometheus` image) | `check rules`: 18 internal and 5 public rules; `test rules`: `live-alerts`, `subscription-alerts`, `meta-check-alerts` all SUCCESS |
| `just check-node-format` (after `just web-install`) | exit 0 |

Not done, as before: a real `docker stop` on the production image; Mimir ingestion of the rules; the
weekly script and the systemd units on a real host with Compose (the units were verified with
`systemd-analyze`, the script against a stub `docker`); the step time at larger sizes is arithmetic.

### 14.2 Leftover in point 3 (Item A)

Source: the third review gate. Points 1, 2, 4 and the minors passed; point 3 had one leftover in
`deploy/maintenance/weekly-meta-check.sh`: the readiness poll piped `compose logs` into `grep -q`
under `pipefail`. `grep -q` leaves at the first `writer_ready` match, the pipe closes while compose
is still writing, compose dies of SIGPIPE, the pipeline fails, and a healthy readiness is counted
as a failed poll whenever enough newer output follows the line. The boundary was also a whole
second, so a start in the same second as an earlier readiness line was not separated from it.

| test (`tests/maintenance-meta-check.sh`) | on an earlier revision | fix |
| --- | --- | --- |
| 6b2: the fake `logs` writes `writer_ready` followed by 30000 further lines (`LOG_NOISE`) | exit 1, `ingest did not report writer_ready within 20s` | the poll captures the whole filtered log (`log=$(dc logs ... \|\| true)`) and then matches with `grep -q <<<"$log"`: no early pipe close |
| 6b3: an earlier readiness line 0.1 s into the same second, the new container starting 0.6 s into it, no new readiness | exit 0 (the earlier line counted as ready) | the boundary is the new container's `StartedAt` (`docker inspect`, after `up`, sub-second); the fake `logs` honours millisecond `--since`. The second before `up` stays as the fallback if inspect fails (earlier, never later). The same start with its own readiness line must still count |

6b4 is the old "only an old line, no new one is not ready" case, moved after 6b3 so that a failed
step is still the state the metrics restore tests start from. The stub also had two dead patterns
(`ps -aq` and `inspect` never matched, so the exit-code branch had never run); both are fixed.
Failure output: raw logs not included in the public release (6b2 with the
an earlier revision script; 6b3 with 6b2 skipped, since the first failure stops the script). The runbook
sentence about the boundary now names `StartedAt`. No YAML changed.

### 14.3 Verification of 14.2

The logs are not included in the public release. `just check` ran to completion once
(exit 0, 149 s, through `mise exec shfmt ruff taplo --`, with the shared `data/tools/bin` on `PATH`
for cargo-deny); an earlier attempt of mine stopped at cargo-deny only because I had put a wrong
path in `PATH`, after fmt, clippy, the Rust tests and the maintenance checks had passed, and was
not counted. `check-maintenance` inside it runs `tests/maintenance-meta-check.sh` (including
6b2, 6b3, 6b4) and `tests/maintenance-units.sh`; both also ran on their own: `ok`. No YAML changed,
so `check-node-format` was not run. Not re-run: the e2e, `check-s3r`, `check-data`, `check-strfry`
(no code outside the maintenance script, its test and docs changed).
