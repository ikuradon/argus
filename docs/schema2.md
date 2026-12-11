# meta.redb schema 2: target-keyed tombstones and per-source kind 5 IDs

Design: an independent review of the deletion handling. The newest-first history walk is a
separate change (docs/kind5-walk.md) and not part of this one.
The proposed wording for `docs/plan.md` (section 7) is in Japanese.

## 1. Summary

- **A kind 5 event is kept as facts about its targets and as the set of kind 5 IDs each source
  holds; the event itself is no longer stored.** `meta.redb` gets five tables with fixed binary
  keys (`tomb_id`, `tomb_addr`, `k5_seen`, `k5_history`, `source_no`) and loses `deletion`,
  `id_tombstone`, `address_tombstone` and `kind5_bootstrap`. `SCHEMA_VERSION` is 2.
- **No behaviour change, proven against the old rules.** A differential property test runs random
  streams of posts and kind 5 events (`e` and `a`, right and wrong signer, duplicates, two
  sources, both arrival orders) through a frozen copy of the earlier revision rules and through the new
  ones: same documents, same blocked set (P3, 2,000 cases per property). The same comparison runs
  through the store: schema 1 file -> `migrate` against a schema 2 store built by the new rules
  (150 cases), and with real binaries (an earlier revision ingests, current binary migrates and ingests the
  rest, against a store built by the current binary alone).
- **A window snapshot reads only its window, exclusions included.** The exclusions a snapshot
  lists come from an index of the exclusion table by `(source, created_at)` (`excl_seen`, the maintainer
  decision after the first round): 14 ms for a window among 250,000 exclusions in the debug guard
  test, against 5.85 s for the scan of an earlier revision; under 1 ms in release in `snapshot_cost` at
  1,000,000 deletions and 250,000 exclusions (it was 0.75 to 0.86 s).
- **The local kind 5 set of a window is a range read.** One 15-minute window among 1,000,000
  stored deletions: 19.6 ms in the debug guard test (an earlier revision: 17.9 s, the guard fails there);
  2 to 7 ms in release among about 7 M (section 5).
- **The write rate stays above 1,000 events/s under a 1 GB memory limit**, with the real write
  path (rules, journal, apply) and the cache `MetaDb` now sizes from the container: about 3,600
  deletions/s on average over a synthetic store of about 7 M with 2.1 targets each, 2,500/s at the end; about
  590 bytes per deletion (allocated), a third or less of schema 1 (section 5).
- **`argus meta-migrate`** converts a stopped schema 1 store offline and keeps the old file; the
  current binary refuses a schema 1 store with a message that names the command (no safe mode). A
  fresh store needs nothing. Runbook: "Moving meta.redb to schema 2".
- **Open: the daily export is not small.** It is about 0.5 GB a day per million deletions (about a third of that with zstd),
  30 times that for the 30 generations kept (section 6); the maintainer has taken it to the owner.

## 2. Tables

Numbers are big-endian, so the byte order of a key is its logical order (`argus-meta/src/keys.rs`).

| table | key | value | replaces |
| --- | --- | --- | --- |
| `tomb_id` | target ID (32) + signer (32) | cutoff `u64`: the latest `created_at` of a deletion of it | `id_tombstone` (JSON keys) |
| `tomb_addr` | kind (2) + pubkey (32) + `d` bytes | cutoff `u64` | `address_tombstone`; the signer is the address pubkey (the rules ignore any other), so it is not repeated |
| `k5_seen` | source number (2) + `created_at` (8) + kind 5 ID (32) | 17 bytes: the source's last receipt of it (generation `u64`, flags: has acquisition time, relay backfill; acquisition time `u64`) | `deletion` (whole event and `sources`) and the kind 5 rows of `source_receipt` |
| `k5_history` | source number `u16` | 9 bytes: done flag, optional `low` cursor | `kind5_bootstrap` |
| `source_no` | source ID | `u16`, assigned once, never reused | - |
| `excl_seen` | source number (2) + `created_at` (8) + event ID (32) | kind `u16` | an index, not a source of truth: one row for every `source_receipt` row of an excluded event |

Unchanged (JSON, byte for byte the schema 1 form): `replacement`, `source_position`, `exclusion`,
`denied_author`, `invalid`, `source_receipt` (posts, and kind 5 events a source sent but does not
hold), `source_removal`, and the journal, header and identity.

The value of `k5_seen` is the receipt, not only the sequence the review proposed: the
reconciliation race check (`reconcile_removal`) and the relay-backfill rule of a confirmed removal
need the generation and the backfill flag of the receipt, which schema 1 read from
`source_receipt`. Keeping them in the row means a removal of a kind 5 reads one row.

## 3. Code

- **argus-rules.** `Deletion` and `MetaOp::Deletion` are gone. `MetaOp::Kind5 { id, source,
  created_at, seen }` records (or, with `seen: false`, forgets) that a source holds a kind 5;
  `MetaOp::History { source, low }` carries the cursor for the history walk; `MetaOp::Bootstrap` still marks
  the history done. `State.kind5` holds the `(source, id)` pairs the batch needs.
  `apply_deletion` (one function for every lane): if the source already holds the kind 5, nothing
  is written; otherwise the row is recorded and every target is applied again (put-max
  tombstones, removal of a present target of the same author). That is idempotent, so the same
  kind 5 from a second source repeats the target work with no effect. A tombstone on a target that
  is itself a kind 5 is written and never read (a kind 5 is not indexed and never consults a
  tombstone); schema 1 skipped it with a `deletion` read. Removing a source forgets its kind 5
  rows and keeps the tombstones.
- **argus-meta.** One apply path for live, spool, relay backfill, restore and journal replay:
  tombstone writes of a batch are buffered and written in key order (put-max), flushed every
  2^20 rows so a restore stays bounded. Readers: `id_tombstone`, `address_tombstone`, `kind5`,
  `kind5_window(source, since, until, stop)` (a range read that polls `stop` first and every 256
  rows), `kind5_rows`, `kind5_history`, `sources`, `counts`. `MetaDb` refuses a schema 1 file with
  `Error::Version(Some(1))`.
- **Cache.** redb's default cache is 1 GiB per open database. `MetaDb` now uses one eighth of the
  lowest memory limit of its cgroup and the cgroup's ancestors (v2 `memory.max`, v1
  `memory.limit_in_bytes`), else of the machine, clamped to 32 MiB..1 GiB: 128 MiB under a 1 GB
  limit, 512 MiB under a 4 GB limit. `meta_open_started` logs `cache_bytes` and
  `memory_limit_bytes`.
- **argus-panoptes.** `View::for_events` reads one `k5_seen` row for an accepted kind 5 (no
  `deletion` read for it or its targets). `reconcile_snapshot` reads the kind 5 items of a window
  with `kind5_window`. `resolve` no longer reports a kind 5 as known: one the relay has and this
  source lacks is fetched by ID from this source and applied (review 3.5; there is no original to
  replay; `reloaded` in `window_checked` is then 0 for kind 5 windows). `reconcile_removal` reads
  the stored receipt of a kind 5 from its `k5_seen` row for the race check, and reads those rows
  only for a kind 5 window (below, "Source removal"). The daily
  export is version 2 (tombstones, `Kind5` rows per source, replacements, irreversible
  exclusions); `--restore-meta` reads versions 1 and 2 (a version 1 `Deletion` row becomes one
  `Kind5` row per source). `--accept-meta-loss` and the kind 5 history fill the new tables
  through the same apply.
- **CLI.** `argus meta-migrate` (section 4).

### Exclusions in a reconciliation snapshot: an index instead of the scan

Review 3.1 drops `ReconcileSnapshot::exclusions` for window requests. The existing test
`panoptes_basis_contains_source_position_windows_exclusions_and_kind5_originals` asserts them, so
the first round kept schema 1's scan of the whole `exclusion` table with a receipt lookup per row:
0.75 to 0.86 s per window at 250,000 exclusions, the only part of a window snapshot that still
grew with the store (every post deleted after it was indexed leaves an irreversible exclusion).
The maintainer's decision (the owner approved removing the store-wide scan): keep the field and its meaning, index the exclusion table by `(source, created_at)`.

- **What a snapshot lists** is unchanged: every event excluded at `now` that the source has a
  receipt of, created in the window, of the requested kind, in ID order.
- **Where it is read from.** `Snapshot::window_exclusions` reads two ranges of the window: the
  `excl_seen` index, for receipts in `source_receipt` (posts, and kind 5 events the source sent but
  does not hold), looking up each listed exclusion (still in force, and the exclusion itself); and,
  for kind 5 or all kinds, the source's `k5_seen` rows that hold a receipt (`generation` above 0),
  looking each ID up in `exclusion`. Schema 1 kept the receipt of a recorded kind 5 in
  `source_receipt` too; the second range is that part.
- **Fixed on the way.** The scan of the first round (earlier revisions) looked receipts up in
  `source_receipt` only, so a kind 5 a source holds and that was excluded later (its author
  denied, say) was missing from that source's exclusions. The `k5_seen` range lists it again, as
  schema 1 did. No reader uses the field today, so nothing visible changed either way.
- **Keeping the index in step**, in the one apply every lane uses (live, spool, backfill,
  restore, journal replay): the first exclusion of an event adds a row for each of its receipts
  (a range of `source_receipt` keys, which begin with the event ID), the last removes them; a
  receipt written for an excluded event adds or moves its row; a receipt removed with a confirmed
  source removal removes its row. A source that has only such receipts gets a number.
- **Built and checked.** `meta-migrate` builds the index from the copied tables and counts it.
  The full check (`meta-check`, and a start that takes the copy path) compares the index with
  `exclusion` and `source_receipt`, row for row and by count, and fails the file
  (`integrity_failed`) on any difference. A restore rebuilds it through the apply (receipts are
  not exported, as in schema 1, so a restored store starts with an empty index).
- **Cost.** Writing a receipt now reads the previous receipt and the exclusion of the event (two
  point lookups); an exclusion that comes or goes reads that event's receipts.
- Files written by earlier revisions have no `excl_seen` table and fail the full check. Schema
  2 was never released, so `SCHEMA_VERSION` stays 2; such a development store is created again.

### Source removal: no kind 5 rows for a post window

A removal names absent IDs, not their `created_at`, and `k5_seen` is keyed by `created_at`. The
first two rounds read every `k5_seen` row of the source in the removal's window into memory as
soon as one absent ID was not a document, also for a post window: a replaced kind 0 or 30023 (the
daily pass fetches the new version, then confirms the old ID absent) or a post deleted between
snapshot and removal took that path. Monthly windows of a sparse kind are the whole history. The
review measured 3.26 s for one replaced kind 0 next to 1,000,000 rows (debug), with no way to
stop it; the rows alone grow by about 70 MB per million deletions.

- `SourceAction::Reconcile` carries the kind of the window (`kind`, `#[serde(default)]`: wire
  version 1 readers ignore additive fields, and a removal from an older sender reads as kind
  unknown). The relay worker always knows it (`pass(window, kind)`, `PendingRemoval.kind`).
- The writer looks every absent ID up as a document (one point lookup each). Only for a kind 5
  window, or an unknown kind, does it read the kind 5 rows, with `Snapshot::kind5_of`: one range
  read of the window that keeps only the wanted IDs and stops at the last of them.
- The read polls the shutdown condition. A removal that gives up applies nothing (the IDs stay
  until a later pass confirms them absent again), and the flushes and bootstrap marks queued
  behind it in that round are not answered, so no worker takes the removal for committed.
- Guard `argus-panoptes/tests/removal_cost.rs`: 250,000 kind 5 rows of the source, the removal of
  a replaced kind 0 under 200 ms: 655 ms on an earlier revision (fails), 30 µs now.

### Kept as in schema 1, against the review

- **`Invalid { invalid: None }` on every accepted event.** Review 3.1 drops it; it is a rules
  change outside this task's list and costs one journal operation per event. Not changed (a
  follow-up, the maintainer decision).

## 4. Migration

`argus meta-migrate` (`argus-panoptes/src/migrate.rs`, `argus-meta/src/migrate.rs`):

1. takes the data directory lock (`.ingest.lock`); refuses if ingest runs;
2. reads the schema version: 2 means nothing to do (exit 0, `result":"current"`); a file not
   closed cleanly is refused (start and stop the previous release once first); a pending journal
   batch is refused the same way;
3. needs free space equal to `meta.redb` next to it;
4. opens the old file read-only and writes the new one in a private directory under the data
   directory, every table in key order: JSON tables byte for byte (but for the kind 5 receipts
   that move into their `k5_seen` rows), tombstones re-encoded, one `k5_seen` row per stored kind
   5 event and source in its `sources`, a finished `kind5_bootstrap` as `k5_history.done`. An
   unfinished history stays unfinished with no cursor;
5. checks the new file against the old one: row counts, header and identity, every tombstone,
   every `k5_seen` row, every JSON row;
6. keeps the old file as `meta-schema1-<unix>.redb` (hard link), renames the new one over
   `meta.redb` (fsync of file and directory), then runs the full `meta-check` on it, so the next
   start takes the fast path. Log: `meta_migrate_started`, `meta_migrate_finished` with counts and
   `duration_ms`. The data directory lock is held from the start until that check and the final
   report are done: a start attempted meanwhile is refused, never let in between
   the rename and the check.

The current ingest refuses a schema 1 file (exit non-zero, "meta.redb has metadata schema 1: stop
ingest and run `argus meta-migrate`"); it does not enter safe mode and does not record a failure.
It reads the version from the header of the pinned file before the copy check, so
the refusal does not wait for a copy of a multi-GB file and a failed copy cannot latch safe mode
for it. `argus meta-check` of a schema 1 file reports `result":"skipped","reason":"schema_one"`
and leaves `meta-check.json` as it was (m1); the release that wrote the file checks it, which is
the first step of the runbook's migration (m2). A file that was not closed cleanly cannot be read
without a repair: both tell it after the copy (`schema_one` again, with a failed marker in
`meta-check.json`). The header read is a read-only open of the original file. On a damaged file redb can
panic inside it; that is caught (as everywhere a file is read, `Error::Corrupt`), the start goes
on to the copy check as before, and the only trace is redb's panic message on stderr (seen in
`a_check_whose_final_state_write_fails_leaves_the_proof_invalidated`).

If the final `meta-check` of step 6 fails or is skipped, the command exits non-zero **after** the
rename: `meta.redb` is then the schema 2 file and the old one is kept (m3, runbook).

The `excl_seen` rows are written in key order too: sources that only have receipts of excluded
events get their numbers in source ID order first (m6).

A fresh store needs no migration: an empty data directory gets a schema 2 file. For a
measurement store that indexed no posts, the review recommends a fresh store (no posts are indexed there; migrating saves
no relay time because an unfinished history is paged again). The tool is for stores that already
hold posts.

Measured (`schema2-bench migrate`, release, 1 GB memory limit): a schema 1 file of 1,000,000
deletions (1.3 targets each, written by the review's prototype against the earlier revision API, 2,082
MB) migrates in **91 s** to a 162 MB file (rows in key order, so it is compact), peak RSS 327 MB.
The `k5_seen` rows are sorted in memory (59 bytes each), so a store of a few million deletions
should take minutes (roughly linear in the row count) and well under 1 GB of memory, not measured. The
CLI adds the hard link, the rename and the full `meta-check` of the new (small) file. The free
space needed is the size of the old file (the new one is far smaller).

## 5. Measurements

Release build, local SSD, a 16-core development machine (other builds were running at the same time), `systemd-run
--user --scope -p MemoryMax=1G -p MemorySwapMax=0`. `crates/argus-meta/examples/schema2-bench.rs`
runs synthetic kind 5 events (1 to 4 `e` targets, 2.1 on average, 50,000 authors, 12 per second
of history, batches of 1,000) through the real write path minus Tantivy and signatures: the redb
reads of `View::for_events`, `argus_rules::Batch`, the receipt the writer adds, `MetaDb::record`
and `prune_through` (journal write, apply, prune; one durable commit each). The cache is the one
`MetaDb` chose: 128 MiB under the 1 GB limit (the prototype used 256 MiB).

| | 1,000,000 deletions | about 7 M deletions | review 7, prototype at about 7 M |
| --- | ---: | ---: | ---: |
| targets per deletion | 2.1 | 2.1 (about 15 M tombstones) | 1.3 (about 9.4 M) |
| cache | 128 MiB | 128 MiB | 256 MiB |
| total | 155 s | about 2,000 s | 853 s |
| average rate | 6,447 /s | about 3,600 /s | 8,477 /s |
| rate at 1 M / 3 M / 5 M / 7 M | 5,814 (last 100,000) | 5,525 / 3,487 / 2,788 / 2,494 per second | 12,874 / 10,736 / 6,743 / 5,079 |
| file | 529 MB | 4,096 MB (594 B per deletion) | 2,176 MB |
| local set of one 15-minute window (10,800 rows) | 2.4 to 4.4 ms | 2.1 to 7.4 ms | 4.1 ms |
| tombstone lookup, half hits and half misses | 6.7 µs | 58 µs (1,000,000 lookups) | 4.7 µs |
| peak RSS | 160 MB | 207 MB | - |

- **Rate.** At the slow end, 2,500 deletions/s with 2.1 targets each, the store side is still
  2.5 times the 1,000 events/s the relay is asked for, under a 1 GB limit. It is about half the prototype's because this run does more per deletion:
  1.6 times the tombstones, half the cache, and the real write path, which serializes every
  operation into the journal, applies it, then prunes it (two writes of each batch), and adds a
  receipt and an `Invalid` clear per event. The rate falls as `tomb_id` (random keys) outgrows
  the cache and the 1 GB page cache; writing each batch's tombstones in key order is what keeps it
  at this level.
- **File.** redb grows the file in doubling steps (529, 1,058, 2,116, 4,096 MB at 1 M, 3 M, 5 M,
  6.5 M), so 4,096 MB is the allocated size, not the data; it stayed 4,096 MB to the end. Against
  schema 1 (about 2.0 KB per deletion in the prototype) it is a third
  or less.
- **Window.** The local set does not depend on the store size (P12): 2 to 7 ms at about 7 M, against
  5.1 s at 1 M for schema 1 in the prototype and 17.9 s at 1 M in the guard test on an earlier revision.
- **Lookup.** 58 µs at about 7 M is a disk read per lookup: the 4 GB file does not fit the 1 GB
  limit. At 1,000 posts/s that is about 60 ms of writer time per second. Under a 4 GB limit
  the cache is 512 MiB.
- Under the 1 GB limit nothing was killed; the redb cache `MetaDb` chose is what keeps the process
  at about 200 MB (the prototype's first run with redb's 1 GiB default was killed at 4.2 M).

The maintainer's `snapshot_cost` bench (`crates/argus-panoptes/tests/snapshot_cost.rs`, release,
the full `Writer` with Tantivy, data in the page cache, an empty window so only the store-wide
part is measured; one deletion in four hits an indexed note, so there are a quarter as many
exclusions as deletions):

| deletions (+ exclusions) | kind 5 snapshot, schema 1 | kind 5, schema 2 with the exclusion scan | kind 1, same | kind 5 and kind 1, with `excl_seen` |
| ---: | ---: | ---: | ---: | ---: |
| 250,000 (62,500) | 411 ms | 256 ms | 219 ms | under 1 ms |
| 500,000 (125,000) | 849 ms | 363 ms | 301 ms | under 1 ms |
| 1,000,000 (250,000) | 1,831 ms | 748 ms | 858 ms | under 1 ms |

The first round removed the deletion part (the kind 5 and kind 1 columns cost the same); what was
left was the exclusion scan, and the index removes it (section 3). The guard test
`crates/argus-panoptes/tests/exclusion_cost.rs` (debug, 250,000 exclusions with receipts of the
source, 900 in the window, the full `Writer`): 5.85 s on an earlier revision, failing its 1 s bound; 14 ms
with the index.

## 6. The daily export

The export (`backup.rs`, version 2) writes one JSON row per tombstone, `Kind5` row, replacement
and irreversible exclusion. Measured with the same rows `Snapshot::export` gives the backup code:

| | rows | size | time | `zstd -3` |
| --- | ---: | ---: | ---: | ---: |
| 1,000,000 deletions | 3,100,115 | 510 MB | 6.8 s | - |
| about 7 M deletions | about 22 M | about 3,700 MB | 84.6 s | about 1,300 MiB (36 %) |

About 165 bytes per row, most of it two 64-character hex strings. 30 generations of a store of about 7 M deletions are
about **110 GB** uncompressed (40 GB with zstd), and the export runs once a day inside ingest for
about 85 s plus the disk write. The plan's "量は小さい" no longer holds, as the review said (it
expected about 1 GB a day with 1.3 targets). Schema 1's export at the same scale would have been
larger still (the whole kind 5 events). Not changed here (the task says not to build an
incremental export); options are in section 8. D49 then compressed it and changed the retention
(`docs/meta-export.md`); this section describes the export before that.

## 7. Proposed wording for docs/plan.md (the maintainer edits plan.md)

C21 and the places that name "kind 5 の原本":

- §(redb を失った): 「ingest は毎日、墓標・kind 5 の原本・除外 ID（恒久のもの）を …（30 世代残す。量は
  小さい）」 → 「ingest は毎日、墓標・取り込み元ごとの kind 5 の ID・置き換え・除外 ID（恒久のもの）を
  … に JSONL でまとめて書き出す（30 世代残す。削除 100 万件あたり 1 世代約 0.5 GB（zstd で約 3 分の 1）に
  なる。§6 の判断待ち）」。
- §(tantivy だけを失った)、図、§記録: 「墓標・kind 5 の原本・置き換え」 → 「墓標・取り込み元ごとの
  kind 5 の ID・置き換え」。
- §対象: 「kind 5（索引には入れず、redb の墓標と kind 5 の原本に使う）」 → 「kind 5（索引には入れず、
  redb の墓標と取り込み元ごとの kind 5 の ID に使う。イベント本体は保存しない）」。
- §突き合わせ: 「取り込み元の kind 5 の集合と redb の kind 5 の原本（出どころつき）を比べる」 →
  「取り込み元の kind 5 の集合と redb の取り込み元ごとの kind 5 の ID（`k5_seen`、作成時刻順の範囲
  読み）を比べる。relay にあって手元にない kind 5 はその取り込み元から ID で取り寄せる」。
- S1 の `argus-meta` の説明: 「記録・墓標・kind 5 の原本・…」 → 「記録・墓標（対象 ID＋署名者、
  アドレス）・取り込み元ごとの kind 5 の ID と履歴の位置・…」。
- 「上流から消えた kind 5 の原本を手元に安全に残していると…」: 手元に残るのは ID と墓標で、意味は
  変わらない（墓標は残り、その取り込み元の ID だけが外れる）。
- 版: 「メタデータのスキーマ版は 2。版 1 の `meta.redb` は `argus meta-migrate`（停止中・旧ファイルを
  残す）で移す。新しいデータ領域は移行不要」。

## 8. Decisions

1. **Daily export size** (section 6): open; the maintainer has taken it to the owner. Unchanged here.
2. **Exclusions in window snapshots**: decided, an index by `(source, created_at)`; done (section
   3).
3. **Debug build of redb in tests**: decided, `[profile.dev.package.redb] opt-level = 3` is in the
   workspace `Cargo.toml` (test time only). The P12 guard went from about 48 s to 9 s.
4. `Invalid { invalid: None }` per accepted event stays (follow-up).

## 9. Tests

Tests first: recorded on an earlier revision before the implementation.

| # | test | on an earlier revision |
| --- | --- | --- |
| P3 | `argus-rules/tests/schema2.rs`: `schema_two_rules_match_schema_one`, `arrival_order_does_not_change_the_store` (proptest, 2,000 cases each; old rules frozen in `tests/legacy`) | does not compile (no `MetaOp::Kind5`, no `State.kind5`) |
| P1 | `p1_a_tombstone_blocks_a_later_target_in_the_same_batch_and_after_a_commit` | same |
| P2 | `p2_a_kind_five_removes_its_target_in_the_batch_that_records_it` | same |
| P4 | `p4_another_signers_kind_five_neither_removes_nor_blocks` | same |
| P5 | `p5_address_tombstones_cut_at_the_deletion_time` (`30023` and `0:<pubkey>:`) | same |
| - | `a_duplicate_kind_five_from_the_same_source_writes_nothing`, `removing_a_source_keeps_the_tombstones` | same |
| P10 | rules `removing_a_source_keeps_the_tombstones`; e2e `monthly_scan_time_budget_yields_to_unvisited_windows_without_removal` (A's row removed after a confirmed absence, the tombstone and its cutoff stay) and `unconfirmed_extra_kind5_allows_startup_and_retains_original_and_tombstone` (an unconfirmed absence keeps the row and the tombstone) | adapted (they read `deletion`) |
| P11 | `tests/s2a.rs` `kill9_journal_commit_and_publication` (six C15 kill points) now also checks the `k5_seen` row and the tombstone with its cutoff | adapted |
| P12 | `argus-meta/tests/cost.rs`: the kind 5 rows of one window among 1,000,000 stored must be read in under 1 s (best of 3) | 17.9 s, fails (same assertion against the schema 1 `deletions()` scan) |
| P12, exclusions | `argus-panoptes/tests/exclusion_cost.rs`: `Writer::reconcile_snapshot` of one window over 250,000 exclusions with receipts of the source, kind 1 and all kinds, under 1 s, listing exactly the 900 of the window in ID order | on an earlier revision: 5.85 s, fails the bound (the list itself was right) |
| I1 | `argus-panoptes/tests/removal_cost.rs`: with 250,000 kind 5 rows of the source, the removal of a replaced kind 0 under 200 ms (best of 3) and a kind 5 `Writer::reconcile_snapshot` of one window under 1 s listing its 900 rows; a post window never removes a kind 5 ID, a stop applies nothing, a kind 5 window and an older removal without `kind` remove | on an earlier revision: 655 ms, fails |
| m1, m4 | `tests/s2a.rs` `a_schema_one_store_is_reported_as_such_and_never_copied_or_marked_failed`: `meta-check` of a schema 1 file says `schema_one` and leaves its record; a start refuses it with no `meta_validate_started`, no `SAFE_MODE`, the file unchanged | on an earlier revision: `integrity_failed` with `failed: true`; the start copied first |
| m5 | `argus-panoptes/tests/schema2_cases.rs`: an address tombstone blocks an older version delivered in a later batch (M4); a kind 5 received again after the basis is not removed, and is against a later basis (M5); a version 1 `Deletion` row restores its kind 5 IDs for each source (M6). `tests/s2a.rs` `meta_migrate_refuses_while_the_data_directory_lock_is_held` | each fails with its mutation, and the lock test with the lock dropped |
| index | `argus-meta/tests/exclusion_index.rs`: 40 random streams of exclusions coming and going, receipts (kind 5 receipts in `k5_seen` rows or in `source_receipt`), spool-recorded kind 5 events and confirmed removals, compared after every batch with schema 1's answer (every receipt in one table) and passed through the full check; a window read can stop; a missing, extra or wrong-kind index row fails `verify` and the copy check of `meta-check`; a restore keeps the index in step | - |
| migrate | `argus-meta/tests/migrate.rs`: 150 generated cases, schema 1 file -> `migrate` vs. the new rules applied to a schema 2 store, including the exclusions of every source window and kind against schema 1's scan of the old file, and the full check of both files; refusals (schema 2 input, pending journal, existing destination) | - |
| migrate | `tests/meta_migrate.rs` (ignored; `ARGUS_SCHEMA1_BIN`): real binaries, 6 seeds, documents, tombstones and kind 5 rows equal, deleted posts sent again stay out, schema 1 store refused without safe mode, second run is a no-op, `meta-check` passes | - |
| meta | `argus-meta/tests/journal.rs`: window read equals a full scan and can stop; receipts follow the row; history cursor and fence; latest cutoff kept; schema 1 file refused and identified | - |

Mutation check: three bugs injected by hand into the new rules (among them: a deletion writes no
address tombstone; a removed source keeps its kind 5 rows) were each caught by P3. Three more into
the index (a receipt of an excluded event not indexed; the `k5_seen` range left out; a removed
receipt left in the index) were each caught by `exclusion_index.rs`.

Tests whose expectations changed, and why (only readers of dropped tables):

- s2b `kind5_bootstrap_precedes_posts_and_reconcile_uses_redb_originals`: the kind 5 another
  source recorded is now fetched from this source by ID instead of replayed from the stored
  original (review 3.5); it asserts the per-source sets and the tombstone's cutoff instead of the
  stored event. Name kept because other documents refer to it.
- s2c, s2a, persist, malformed, shutdown_scan, bootstrap_throughput: `deletion(id)` became "the
  source holds the kind 5" (`k5_seen`).
- s2c `monthly_scan_time_budget_yields_to_unvisited_windows_without_removal` ended with "the stored
  original of `old` is still there". In schema 1 a row whose `sources` had become empty passed
  that: the startup history check confirms `old` absent from A and removes A's record of it, in
  both schemas (checked in schema 2: no source left, a removal recorded). It now checks what the
  original stood for, the tombstone with its cutoff (P10).
- shutdown_scan `sigterm_while_the_writer_builds_a_large_kind5_snapshot` needs a kind 5 snapshot
  that takes seconds. Schema 2 reads only the window, so 100,000 deletions of another source no
  longer slow it down (the snapshot was answered before the stop), and with the exclusion index
  neither do exclusions of other sources. The test now preloads 100,000 kind 5 events dated 30
  days ahead as fetched from A by a relay backfill: each is refused as from the future, so A's
  whole-history snapshot lists 100,000 exclusions, one lookup each (about 1.6 s in a debug build).
  Every assertion is unchanged and the stop lands inside the read.
- `argus-panoptes/tests/resolve_stop.rs`: it needed many known IDs for the writer to scan; known
  kind 5 events no longer count as known, so it uses posts.
- `argus-rules/tests/rules.rs`: counts `Kind5 { seen: true }` instead of `Deletion`.

## 10. Verification

On the development branch, rustc 1.100.0, the development machine (16 cores, other builds running):

| command | result |
| --- | --- |
| `just check` (fmt, clippy `--all-features -D warnings`, `cargo test --workspace`, cargo-deny), three runs at an earlier revision | passed three times, 316 tests each, 0 failed |
| `just check-data` | passed (real corpus IDs and signatures, corpus ground truth, corpus spool ingest) |
| `just check-strfry` | passed |
| `cargo test -p argus-artemis` | 32 passed |
| `just e2e` | first run: 139 passed, 2 failed (the two cases in section 9, fixed; both then passed alone); second run after the fix: 141 passed, 0 failed, 2 ignored (the known `bootstrap_rate` flake did not occur) |
| `tests/meta_migrate.rs` with `ARGUS_SCHEMA1_BIN` built from an earlier revision | passed, 6 seeds |
| `schema2-bench` at 1 M and about 7 M under `MemoryMax=1G`; `migrate` at 1 M; `snapshot_cost` at 1 M | section 5 and section 4 |

After the exclusion index (second round, at an earlier revision):

| command | result |
| --- | --- |
| `just check`, four runs | runs 2 to 4 passed, 321 tests each, 0 failed; run 1 failed five `tests/s2a.rs` cases on their 20 s and 30 s process timeouts (the suite took 56 s instead of 24 to 28 s, with another workspace's e2e build loading the machine); `s2a` then passed three times alone under a load average of 9 to 20 |
| `just e2e` | 141 passed, 0 failed, 2 ignored |
| `just check-data`, `just check-strfry` | passed |
| `cargo test -p argus-artemis` | 32 passed |

After the review fixes (third round, at an earlier revision plus this record):

| command | result |
| --- | --- |
| `just check`, three runs | passed three times, 328 tests each, 0 failed (253 to 286 s); no `s2a` timeout occurred, so there was none to rerun alone. Each run prints one redb panic message from a child process (section 4, the header read of a damaged file); the test passes |
| `just e2e` | 141 passed, 0 failed, 2 ignored |
| `just check-data`, `just check-strfry` | passed |
| `cargo test -p argus-artemis` | 32 passed |

The synthetic stores, the export and the schema 1 file were written under a
local temporary directory and deleted after the measurement.
