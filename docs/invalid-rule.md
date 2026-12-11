# When a copy is recorded as `Invalid`

Plan §10.12 ("公開の前に直す"), found in a pre-release review.
Tests: `tests/e2e/invalid.rs` (all lanes, P10, the forged deletion, malformed isolation still holding),
`crates/argus-rules/tests/rules.rs` (`only_an_exact_id_reply_with_a_bad_signature_is_recorded_invalid`),
`crates/argus-meta/tests/journal.rs` (`an_invalid_row_of_reason_id_is_ignored_and_pruned`),
`crates/argus-artemis/src/spool.rs` (`a_spooled_record_is_never_an_exact_id_reply`).

## The rule

A durable `Invalid` row `(ID, source)` (7 days, `INVALID_TTL`) means "this source's stored copy of
this ID is bad, do not fetch it from this source again until the row expires". Every later NEG of
the source skips the ID (`SkipReason::Invalid`), so the row must be written only when that claim has
been shown. It is written in two cases, and only from an **exact-ID reply**, a copy the relay
delivered in answer to `REQ {ids:[…]}` for that ID:

1. The copy fails the signature check while its content hashes to the requested ID
   (`Rejection::Signature` on a `SourcedEvent` with `exact_id`). The ID check passed, so the copy is
   the event the relay stores under that ID, and its signature is bad.
2. The copy cannot be decoded at all and its readable `id` is one of the requested IDs (malformed isolation,
   `record_malformed`, reason `malformed`). Unchanged.

Nothing else writes a row:

- **`Rejection::Id`, in any lane.** The content does not hash to the claimed ID, so the copy is not
  the event of that ID, whatever it claims. A row under the claimed ID would let one corrupted or
  forged frame hide the real event (a kind 5 deletion included) from every NEG for 7 days. That is
  P10.
- **A copy from any other lane** (live, startup, staging, spool, the replay of a local original):
  nobody asked the relay for that ID, so the copy may have been changed on the way, and the relay's
  stored copy can still be valid. The walk's page frames already followed this rule (docs/kind5-walk.md): a
  page frame that fails the check is fetched by exact ID, and only that reply goes to the judge.

### No row under the computed hash either

A copy failing the ID check hashes to some other ID `H`. Recording `(H, source)` was considered and
rejected:

- The source never claimed to hold `H`; NEG lists stored events under their claimed IDs. A row for
  `H` therefore proves nothing about any stored copy.
- It can do harm: take a real event `E` and change only its `id` field; the copy hashes to `E`'s ID,
  and a row under the computed hash would hide `E` from that source for 7 days. The hash is chosen
  by whoever changed the frame.
- It buys nothing: a frame with a wrong ID is never indexed, and the relay's real copy of `H`, if it
  has one, is fetched and judged on its own.

## What the other lanes keep: the in-memory hint

A copy the judge rejects for its ID or signature without writing a row leaves the same bounded,
expiring, in-memory hint a dropped malformed live frame leaves (malformed isolation, `LiveHints`: 1,024 IDs per
source, 26 hours, lost on restart). For `Rejection::Id` it is the claimed ID, the one the relay would
list. The hint does one thing: the hourly pass and the latest-event watchdog do not take the ID for
a live gap and do not reconnect for it. It never excludes anything. The next NEG still finds the ID
missing and fetches it by exact ID, and that reply decides: a valid copy is ingested; a reply with a
bad signature writes the row; a reply that does not hash to the requested ID is rejected again and
writes nothing.

The ingest loop collects these IDs as it judges (`argus-ingest/src/lib.rs`, `apply`) and notes them
(`Runtime::note_rejected`) after the batch commits and before any flush of that iteration is
answered, so a pass that waits on a flush sees them. Only a source that is a configured relay has
hints: a spool source has none (a relay backfill record carries its relay's ID and hints there,
which only spares a reconnect).

## Each path

| Path | Copy | Before | Now |
| --- | --- | --- | --- |
| live (`live_stream`, `drain_staging`, startup `handoff` on `live`) | fails ID or signature | row under the claimed ID | hint only |
| startup (`kind5-startup`, `await_eose`) | fails ID or signature | row under the claimed ID | hint only |
| reconcile, exact-ID fetch (`fetch_positive`) | fails signature, hashes to the requested ID | row | row (unchanged) |
| reconcile, exact-ID fetch | fails ID | row under the claimed ID | hint only, fetched again next pass |
| reconcile, replay of a local original (`known`) | never fails (it was verified when stored) | — | — |
| walk, page frame | not verified | not sent to the judge, fetched by exact ID | unchanged |
| walk, exact-ID copy of a page frame | fails signature | row | row (unchanged) |
| walk, exact-ID copy of a page frame | fails ID | row under the claimed ID; the frame accounted for as bad | nothing; the frame is unresolved: its page's range is compared by NEG before the cursor moves, and the copy's time only bounds that NEG when the page has no accounted time |
| any exact-ID fetch | malformed, requested ID | row `malformed` | unchanged |
| spool, relay backfill | fails ID or signature | row under the record's source | nothing: the spool reader clears `exact_id` on every record |

`SourcedEvent::exact_id` (serde default `false`, left out when false, so staged and spooled records
keep their format and an older reader still reads them) is set only where this process received the
relay's answer to an exact-ID request: `reconcile.rs` (the `fetch_positive` loop, `emit_exact`),
`walk.rs` (`account`, the exact-ID copies) and the test-only `fetch_held` control. A spool file is
not such an answer, whatever it says: `Spool::read` sets `exact_id` to false, so no spool record can
write a row for any source. The decision is one function,
`argus_rules::records_invalid`, used by the rules (the row) and by the ingest loop (the hint).

### A relay copy that never hashes to its ID

A relay that stores content which does not hash to the stored ID (a corrupted store) is now asked
for that ID on every pass whose window holds it: one exact-ID request, one rejection, no row, and
the window completes. It never stalls (in the walk too: its frame is unresolved and the page's
range NEG rejects it the same way). It normally does not reconnect either: every rejection
renews the hint for 26 hours, and the daily pass, 24 hours apart, rejects it again before the hint
lapses. The slack is two hours: after a restart (hints are lost) or a daily pass late by more than
that, the latest-event watchdog can reconnect once for it, as it would for any gap. The cost is one
ID per window per pass, and it is the price of never trusting a claimed ID. Tests:
`a_stored_copy_failing_its_id_check_is_fetched_each_pass_and_never_recorded`,
`a_stored_kind5_that_never_hashes_to_its_id_does_not_stall_the_walk`.

Such a relay still lists the ID, and that is what makes a relay a source of an indexed event. When
another source's valid copy of the ID is indexed, the next pass of this relay finds the ID known
and adds this relay to the document's sources by replaying the local original, without fetching its
bad copy; the document then stays while either source lists the ID. This is not new: a relay that
lists an ID is taken to hold it, and the old rule did the same once its row expired or when the
other copy came first; a kind 5 deletion still removes it through the tombstone. Test (the `Id`
case): `persist::invalid_id_and_signature_have_source_specific_seven_day_wire_retry`.

## The readers

- `Snapshot::invalid` (argus-meta), the one reader of the table: returns a live row of reason
  `signature` or `malformed`, never a row of reason `id` (only the old rule wrote one). Its callers
  are `Writer::resolve` (the NEG needed sets of reconcile and the walk's re-checks, the latest-event
  watchdog) and `record_malformed` (which writes a `malformed` row over an old `id` row).
- `prune_expired` (every maintenance pass, the first right after open) deletes expired rows, and
  every row of reason `id`.
- Snapshots (`window_exclusions`, the export, the backup) never read `invalid`; nothing changes.
- `argus_sync_excluded{reason="invalid_id"}` stays as a series and is always 0 from now on.
- The walk's direct page accounting never consults `invalid`, as before: a page frame is
  accounted for from the copies the relay delivers, not from a row. The walk's range and second
  NEGs do read it, through `Writer::resolve` (above).

## Rows written by the old rule

- **Reason `id`**: always wrong under this rule. They are ignored by `resolve` from the first start
  of this version and removed by the first maintenance pass. No marker and no migration: no new code
  writes one, so the cleanup is idempotent.
- **Reason `signature`**: a row from an exact-ID reply is right, a row from a live or startup copy
  may not be, and the row does not say which lane wrote it. They are left to expire (at most 7 days
  after the last old-version write). The risk is small: strfry verifies signatures before it stores
  an event, so a live copy with a bad signature needs a change on the way, and the hidden ID is
  picked up again after the row expires: by the next daily pass if the event lies in the source's
  window (30 days by default), by the next monthly pass if it is older. Fresh measurement stores
  (schema 2, started empty) have none.
- **Reason `malformed`**: written only from exact-ID replies; right, kept.

## What does not change

C5(c), C16 and the four deletion conditions, the startup and spool fences, the walk's one-frame rule
(docs/kind5-walk.md), malformed isolation, the shutdown bounds, D45/D46, C25 (ID and signature are
verified before anything is indexed: a rejected copy is still never indexed and never a deletion),
kinds 4 and 1059 never indexed. The other judge rejections (allowlist, denylist, future, size,
NIP-40) keep their exclusions (plan §3.6). No log line carries content, an ID or an npub.
