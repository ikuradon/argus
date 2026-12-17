# The kind 5 history walk

Builds on schema 2 (`docs/schema2.md`).
The maintainer carries the proposals of section 1 into `plan.md`.

## 1. Design (proposal for plan.md §3.6)

Before the startup fence opens, every relay source reads its whole kind 5 history once. Schema 2
keeps every kind 5 the ingest has seen in `k5_seen` (source, `created_at`, id), so the history no
longer needs a window tree, a COUNT pre-check or the timeout-split checkpoint
(`reconcile-bootstrap/`). The first read is a plain newest-first paging; every later comparison is
a NEG against `k5_seen`.

- **Order.** The live kind 5 subscription opens first (as before), then the walk starts. Anything
  the relay accepts after the subscription opened comes live; the walk covers what it already held.
- **Pages.** `REQ {kinds:[5], until: U, limit: L}` with `L` = the source's fetch limit (500), one
  subscription per page, closed at EOSE. The first page has no `until`.
- **Cursor.** One durable value per source, `k5_history.low` (`MetaOp::History`). Meaning: every
  kind 5 the relay held with `created_at > low` has been sent to the writer. The walker sends the
  cursor after the page's events on the same writer channel, so the cursor commits in the same
  commit as those rows or a later one, never before them. The next page asks `until = low`
  (inclusive), because a page can end inside a second.
- **One rule for every frame** (it replaces the per-field cases of G1 and
  I1). A frame of a page is *accounted for* when it is
  - (a) a verified event (valid ID and signature, `Event::verify`, the judge's check): the page's
    own copy, or the exact-ID copy the relay delivered for the frame's ID; or
  - (b) a frame whose exact-ID copy the relay *delivered* and that is bad too: malformed
    (isolated as malformed, `Invalid`), or hashing to the requested ID with a bad signature (handed to the
    judge, which records `Invalid`). Only the relay's own stored copy proves a copy bad. A
    delivered copy that fails the ID check proves nothing (its content is not the event of the ID
    it claims; docs/invalid-rule.md): its frame is unresolved.

  Every other frame is *unresolved*: no readable ID (anonymous), no readable `created_at`
  (untimed), no exact-ID copy delivered (a missing reply, or a claimed ID with nothing behind it,
  such as an ID with one digit changed), a delivered copy that fails the ID check, or a valid copy
  that is no kind 5. Before the cursor moves,
  the walk fetches every frame that is neither verified nor a duplicate by exact ID, through the
  path a reconciliation uses (`fetch_positive`); a failed fetch is retried
  (`history_page_failed`, reasons `malformed_fetch_timeout`, `malformed_fetch_failed`). Then:
  - **Times.** Only accounted frames place the page: a verified event's `created_at`, or the
    `created_at` of a delivered bad copy where it can be read (that is the relay's stored copy, so
    an event malformed for good, like the content-`null` kind 5 of a production relay, still places
    its page and never stalls the walk). An unresolved frame's time is never used: a corrupted
    `created_at` is often still readable, and a wrong, older one would move the cursor past events
    no page read. One exception, which still never moves the cursor without a NEG: on a page with
    no accounted time, the oldest `created_at` of a delivered copy that failed the ID check bounds
    the page, and the NEG below compares `[that time, U]` (or that second) before the cursor goes
    there. Any bound is safe once that range is compared, and so a relay copy that never hashes to
    its ID, alone on a page, cannot stall the walk: the NEG's exact-ID fetch rejects it and the
    window completes, as in any reconciliation. With no accounted time and no such copy the page
    gives no cursor: the walk fails closed and asks it again (`history_page_failed`, reason
    `page_unreadable`, with backoff; see the runbook below).
  - **NEG.** A page with any unresolved frame moves the cursor to `oldest` only after
    `[oldest, U]` (`[oldest, ∞)` before the first cursor, cut at now + 15 min as in the re-check) is
    compared with `k5_seen` by NEG (`history_page_unresolved`, warn). The relay's own ID set finds
    the real event by set difference, whatever the frame showed, and the NEG's exact-ID fetch
    decides it. That NEG returns only once complete: an incomplete or split window is compared
    again and a stop ends the walk, so the cursor stays where it is.
  - **No rejection** is recorded for an unresolved frame: a missing copy or a claimed ID proves
    nothing about the stored event, and an `Invalid` row would mask the valid exact-ID copy in every
    later NEG for its seven days (I1).

  **Why this is complete.** The cursor moves from `U` to `oldest`, the oldest accounted time of the
  page. An event the relay holds with `created_at > oldest` (and at or below `U`; above `U` the
  earlier cursor already covers it) is either one of the page's accounted frames, or it was not
  accounted for: then the page had an unresolved frame (the event's own frame, corrupted) or no
  frame for it at all. A page that leaves out an event newer than one it returns breaks the
  newest-first order of `REQ`, which is the relay's contract; a corrupted frame is an unresolved one.
  With an unresolved frame, the NEG of `[oldest, U]` compares the relay's whole set in that range
  with `k5_seen` and fetches what is missing. An event at or below `oldest` is read again by the
  next page, whose `until = oldest` is inclusive. A page all in the cursor's second goes to the
  one-second NEG below, which covers that second, and the next page reads below it.
- **Duplicates.** The next page starts in the oldest second of the last one and reads part of it
  again. A frame whose ID the last page accounted for is a `duplicate`: not sent or fetched again,
  and it places the page by the time its first read placed. A frame the last page left unresolved
  is examined again from scratch, so a valid second read is never taken for a duplicate. A frame
  with no readable ID or `created_at` cannot be told apart and is unresolved on every read.
- **Next step** (`next(until, frames, oldest)`):
  - no frames: **done**, if one `COUNT {kinds:[5], until: U}` (no `until` before the first cursor)
    also answers an exact 0 (the maintainer hardening after review): a count marked `approximate` or
    `limited` is no proof, whatever its value (as an ordinary reconciliation window
    already required). This and second 0 (below) are the only ends. A short page is never
    the end, because the relay may cap its answers below `L`; the page after it asks
    `until = oldest` and the walk ends only when a request at or below the cursor returns no frames
    at all. If the COUNT is not an exact 0, times out or fails, the empty page is asked again
    (`history_page_failed`, reason `history_count_nonzero`, `history_count_approximate`,
    `history_count_timeout` or `history_count_failed`): a relay that answers every REQ with a bare
    EOSE while it holds kind 5 events never opens the fence.
  - no accounted time in a non-empty page: no cursor; the page is asked again (see above).
  - unresolved frames and `oldest < U`: the NEG of `[oldest, U]` (above), then the next page at
    `until = oldest`.
  - `oldest >= until` (every frame is in the cursor's second, so paging cannot get below it: 500 or
    more kind 5 in one second, or a relay capped lower than that second's count): the one second
    `[U, U]` is compared by NEG (the ordinary `scan` with its COUNT, NEG, exact-ID fetch and
    absence rules), then the walk continues at `U - 1`. When `U` is 0 the walk ends there, with
    no end COUNT: `created_at` is unsigned, so nothing lies below second 0, and the
    completed NEG of `[0, 0]` (its own COUNT, NEG and exact-ID fetch) is the proof that every kind 5
    of that second is read. An end COUNT `{kinds:[5], until: 0}` would count those very events and
    could never be 0. The `history_progress` line of that step has `step=second` and no `next`.
  - otherwise: the next page at `until = oldest`. It reads the rest of that second again; those
    re-reads are `duplicates` (above).
- **Resume.** On start, if the source has a cursor and is not done, the range it already walked,
  `[low, ∞)`, is first compared with `k5_seen` by NEG, newest first: contiguous windows of about
  200,000 local rows cut from the local keys (`Snapshot::kind5_windows`) up to now + 15 min (the
  future tolerance: later kind 5 are refused, so nothing local is newer), then
  `[now + 15 min + 1, u64::MAX]` as a window of its own. So a window that splits (COUNT over the
  threshold, or a COUNT/NEG timeout) halves real time, not 2^64 seconds. A window
  that does not finish is retried on the same startup subscription from its unfinished part. This
  catches kind 5 the relay accepted while nothing was listening (a restart, a lost startup
  subscription). Its cost is the walked range, not a tree. Then the walk continues at
  `until = low`. (Tests set the rows per window with the `recheck_rows` option.)
- **Done.** After the last page every row is flushed and committed, then `kind5_bootstrap_finished`
  is logged. `done` in `k5_history` is set only by the handoff of the startup fence, as before, so
  a stop between the two re-checks and finds nothing left.
- **Stops.** A stop request, a lost writer or a lost startup subscription ends the walk between
  pages, at a page wait or inside the NEG step, within the shutdown bounds (relay waits end within
  25 ms). A stop is never done and never absence; the cursor never passes rows that are not
  committed.
- **Later comparisons.** The hourly, daily and monthly scans compare kind 5 windows with
  `k5_seen` by NEG (`Snapshot::kind5_window`); the old kind 5 scan over the tombstones is gone.
- **Rates.** History pages and the NEG steps of the walk are requests of the history lane: they
  take tokens only from the boost total (4/s per relay at night while the fence is closed; 2/s for
  ordinary requests) or, without a boost, from the ordinary bucket. Events of the history lane
  take tokens from their own bucket, `history_events_per_second` (default 2,000); every other lane
  keeps `events_per_second`. Requests per second do not change.
- **Unchanged contracts.** C5(c), C11 (the pages send no NEG-OPEN and need no COUNT before them;
  the one COUNT after the last page confirms the end; the NEG steps of a dense second and of the
  re-check are the ordinary scan, which keeps its COUNT pre-check before every NEG-OPEN), C16, the four deletion conditions, the startup fence, the spool fence,
  malformed isolation, the shutdown guarantees, D45/D46. Kinds 4 and 1059 are never indexed.
  No log line carries content, IDs or npub.

### Cost

A walk of `N` kind 5 events costs about `N / 500` pages plus one NEG per second holding 500 or more
events and one COUNT at the end, and about `N` events against the history events budget. With 2,000 events/s and pages of
500, four pages a second are enough; the requests budget (4/s) and the events budget meet at the
same point. Duplicates are the re-read tail second of each page (small unless seconds are dense).

## 2. Logs

All at info unless noted; none carries content, IDs or npub.

| phase | when | fields |
| --- | --- | --- |
| `history_recheck_started` | a resumed walk starts its NEG of the walked range | `source`, `since` (= `low`), `windows` (the data windows and the one after now + 15 min) |
| `window_checked` (trigger `bootstrap`) | each NEG window of the re-check or of a dense second | as before |
| `history_rechecked` | the re-check found the walked range complete | `source`, `since` |
| `history_progress` | after every page | `source`, `until` (asked), `oldest` (the oldest accounted time, see "One rule for every frame"), `next` (next `until`; absent when done), `step` (`page`, `second`, `done`), `frames`, `events` (verified page events sent), `duplicates` (frames the last page accounted for), `malformed` (undecodable frames read, duplicates apart), `refetched` (frames whose delivered exact-ID copy was verified and sent instead), `isolated` (frames whose delivered exact-ID copy was bad too: isolated, or handed to the judge), `unresolved` (frames neither: their range is compared by NEG), `ms` |
| `history_neg_retry` (warn) | a history NEG (an unresolved page's range, a dense second or the re-check) left windows incomplete; it is compared again after `retry_ms`, which doubles from 250 ms to at most 30 s while it keeps failing; also counts `argus_sync_incomplete_total{source, reason="history_neg_incomplete"}` | `source`, `since`, `until` (the range), `windows` (incomplete), `attempt`, `retry_ms` |
| `history_page_unresolved` (warn) | a page held unresolved frames next to accounted ones; its range is compared by NEG before the cursor moves | `source`, `since` (= `oldest`), `until` (the page's `until`, `u64::MAX` before the first cursor), `unresolved` (frames) |
| `history_page_failed` (warn) | a page (or the exact-ID fetch of its malformed IDs) that did not complete; it is asked again after `retry_ms`, which doubles from 250 ms to at most 30 s while the same page keeps failing | `source`, `until`, `reason` (`page_timeout`, `page_limit`, `page_closed`, `page_disconnected`, `page_protocol`, `page_unreadable`, `malformed_fetch_timeout`, `malformed_fetch_failed`, `history_count_nonzero`, `history_count_approximate`, `history_count_timeout`, `history_count_failed`), `attempt` (1 for the first failure of this page), `retry_ms` |
| `kind5_bootstrap_finished` | the walk read the whole history and it is committed | `source`, `since` (0), `generation`, `pages`, `frames`, `events`, `duplicates`, `malformed`, `seconds` (NEG seconds), `unresolved` (pages whose range was compared by NEG), `refetched`, `isolated` |

`history_page_failed` also counts `argus_sync_incomplete_total{source, reason}`.

## 3. Runbook

- **Settings.** `[[sources]] history_events_per_second` (optional, default 2,000; point 3 of item
  43). It limits only the events of the history walk. The requests stay within
  `requests_per_second` and the boost (`bootstrap_requests_per_second = 4` with
  `requests_per_second = 2` on production).
- **Fresh store.** Start the ingest at the start of an approved night window as in runbook §3. The
  walk starts as soon as the live kind 5 subscription is open. Watch `history_progress`: `next`
  goes down in time, `events` per page is near 500, `ms` per page is about 250 at 2,000 events/s.
  The walk is at its end when a line with `step=done` and `frames=0` (its end COUNT was 0), or
  one with `step=second`, `until=0` and no `next` (second 0 compared by NEG), is
  followed by `kind5_bootstrap_finished`; the fence opens when every source has logged it.
- **Time.** About `N / 2,000` seconds at 2,000 events/s: about 500 s per million kind 5
  (1,000,000 / 2,000), plus a short NEG per dense second (section 4 measures it).
- **Stopping.** `docker compose stop ingest` at the end of the night window is safe at any point.
  The next start logs `history_recheck_started`, compares the walked range by NEG (one window of
  about 200,000 local rows per comparison; minutes, not the night) and then continues at the
  cursor.
- **Old stores.** `reconcile-bootstrap/` files of earlier versions are no longer read or written
  and can be left in place.
- **Stuck walk.** Repeated `history_page_failed` with the same `until` means the relay keeps failing
  that page (reason in the line, `attempt` counts up, `retry_ms` grows to 30 s). The fence stays
  closed (fail closed); nothing is lost. While one source cannot be walked the fence stays closed
  for every source; whether to take that source out of `[[sources]]` is the owner's decision, not
  the operator's.
  - Repeated `page_unreadable` means the relay answers the page at that `until` with frames none
    of which is accounted for (no readable `created_at`, no exact-ID copy delivered, and so on: a
    corrupt store or a broken relay): the walk cannot place them in time, so it does not move and
    asks again until the relay answers differently. The operator checks
    `argus_sync_incomplete_total{reason="page_unreadable"}` and the `until` of the lines, reports
    it to the relay operator and the owner, and stops the ingest at the end of the night window as
    usual.
  - Repeated `history_neg_retry` (warn) for the same `since` and `until`, each after
    `window_incomplete` lines with reason `ids_missing` (and `window_checked`, trigger `bootstrap`,
    result `ids_missing`), means the history NEG of that range (after `history_page_unresolved`,
    a dense second or the re-check) finds an ID the relay lists in NEG but does not deliver by
    exact ID. The NEG never completes, so the cursor does not move (fail closed, nothing lost);
    it is asked again with the same backoff (`attempt`, `retry_ms` up to 30 s), and
    `argus_sync_incomplete_total{reason="history_neg_incomplete"}` counts each retry
    (`{reason="ids_missing"}` each incomplete window). The operator reports the `since` and
    `until` of the lines to the relay operator and the owner, and stops the ingest at the end of
    the night window as usual; the owner may take the source out of `[[sources]]`.
  - Repeated `history_count_nonzero` means the relay answers the page empty but counts kind 5 at
    or below the cursor: a relay that does not serve its history by REQ; ask the relay operator.
    Repeated `history_count_approximate` means the relay only estimates its COUNT: the walk cannot
    prove its end there; ask the relay operator.

## 4. Measurement

`history_walk_throughput` (ignored e2e, `tests/e2e/bootstrap_throughput.rs`; optimized build, the
pinned strfry fork `argus-e2e-strfry:4cd3cf6` with `maxFilterLimit` 500 on local NVMe). The relay
holds 305,655 kind 5 events: 300,000 over two years (a third of them packed into twenty days) plus six
seconds of 700 to 1,300 events each. Argus starts empty with the production rates: 2 requests/s
ordinary, the boost of 4 requests/s inside the night window, 1,000 events/s ordinary and 2,000
history events/s. Night 1 is stopped by SIGTERM after 60 s; night 2 runs to
`kind5_bootstrap_finished`.

| | seconds | kind 5 recorded | events/s | requests | requests/s | pages | duplicates | one-second NEGs | page ms (median / p99) |
| --- | ---: | ---: | ---: | --- | ---: | ---: | ---: | ---: | ---: |
| night 1 | 60.2 | 118,763 | 1,974 | 239 REQ | 3.97 | 238 | 237 | 0 | 249 / 445 |
| night 2 | 102.0 | 186,892 | 1,855 | 386 REQ, 9 COUNT, 9 NEG-OPEN, 6 NEG-MSG | 4.02 | 376 | 2,519 | 7 | 249 / 1,465 |

- The walk runs at the events budget: a page of 500 every 250 ms is 2,000 events/s and 4
  requests/s, so both budgets are used at the same time and neither is exceeded.
- The SIGTERM stop was clean (exit 0) and the restart re-checked the 118,763 walked deletions by NEG
  in 1.3 s (one window of the local rows) before it went on.
- Duplicates: one per page (the boundary second read again), plus the dense seconds: a second
  with more events than a page is read by the pages that reach it and then compared by one NEG
  (7: the six bursts, and the oldest second, which the walk always ends with: its last page is all
  in the cursor's second). 2,655 events came from those NEGs by exact ID.
- Night 2's rate (1,855 events/s after the re-check) is lower than night 1's because of the seven
  NEGs (the p99 page time includes them).

**Scaling** (one relay, 2,000 history events/s, 4 requests/s): `N / 500` pages, so
`N / 1,900` to `N / 2,000` seconds (about 500 s per million kind 5), plus one NEG per second
holding more than 500 kind 5 (seconds, each well under 2 s here). A stop and restart adds the
re-check of the walked range: `N / 200,000` windows of 200,000 rows (a NEG of 300,000 events Argus
already holds took about 0.26 s on the local relay; the local side is a key-only read of
`k5_seen`), so minutes at most **on the local strfry**. A slower relay can time out COUNT and NEG on
dense multi-day kind 5 windows; each such window splits and retries, which halves real time (a
handful of splits per window), and with no split checkpoint a later restart pays it again. Not
measured here: the network between the ingest and the relay (a page waits for its tokens, so a
round trip below about 250 ms is hidden; a slower one lowers the rate) and the relay's own load.
