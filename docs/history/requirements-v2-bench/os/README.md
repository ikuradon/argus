# OpenSearch search core on a copy of an index generation

Bench of the OpenSearch backend (argus-os, `argus mirror`, serve `search_backend = "opensearch"`)
on a copy of an index generation of about 10M documents. The copy, the OpenSearch volume and the
bench events were deleted afterwards. No post text, event id or pubkey is stored here.

## Tools
- `ostool/` (Rust, path deps on the crates; build with `cargo build --release` and a target dir outside):
  - `bodies <snapshots> <queries> <now> <limit>`: the query string a user types for each line of
    `../jk/queries.jsonl` (+ `extra.jsonl`) and the exact OpenSearch bodies `argus_os::translate` +
    `search_body` produce (page size `max(2*limit, 20)`, `origin_seq <= P`), both sort modes.
  - `fields <generation dir>`: tantivy `space_usage()` per component and field, plus a sampled
    uncompressed share of the stored fields.
  - `publish <snapshots> <gens> <events> <interval_ms> <keep>`: new generations made like Panoptes
    does (hard-link copy, append, commit payload, atomic CURRENT) from the copy's newest events,
    re-signed with a bench key so they are new events.
  - `oracle`: folded-substring match sets (NFKC, lowercase, kana fold, no FE0E/FE0F, whitespace runs
    merged) for the parity diff; `show`: one event to the terminal for reading a diff locally.
- `backfill.sh`: `argus mirror --backfill` (or a resume with `MIRROR_ARGS=`) with `mon.py` sampling.
- `heap.sh`: recreate the container at one heap (limit heap + 1.5 GiB, 4 CPUs), restart serve, run
  `run.py raw` and `run.py e2e`, record memory/heap/GC/page cache (`pcache.py`, `jvmstat.py`).
- `run.py`: `raw` (bodies to `/argus-events/_search`), `e2e` (`POST /api/search`), `conc` (parallel
  clients), `ids` (all matching ids for a diff, kept local).
- `live.py`: N `live:true` NIP-50 subscriptions over the query mix (minimal WebSocket client).
- `poll.py`: mirror state generation and serve's `argus_serve_live_publication_*` timeline.

## Results
The result files (speed, memory, parity, mirror lag, backfill) are not part of the public release.
`docs/requirements-v2.md` and `docs/runbook-opensearch.md` have the summaries.
