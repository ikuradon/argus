# J vs K, round 3 (requirements-v2 §7.7–§7.9)

K is redesigned from the requirements (§7.8); J and K each get one tuning round. Data: a copy of an
index generation (deleted after the bench). No post text is stored here.

- `os/Dockerfile`: OpenSearch 3.5.0 + analysis-sudachi 3.6.0 (WorksApplications release zip for OpenSearch 3.5.0,
  saved as `sudachi.zip`), analysis-icu, analysis-kuromoji, SudachiDict core 20260723 (the 20261015 dictionary uses
  the new format that this plugin cannot read).
- `os/index.json`: K mapping and analyzers (`content` Sudachi mode A, `content.gram` NFKC + kana fold + punctuation split
  + ICU + CJK bigram, `content.sym` symbols), index sort `created_at` desc.
- `jtool/`: J runner and the bulk exporter (adds `tag` and `host`). `JA_PHRASE=1` is J's tuning round (Japanese words
  as a positional phrase instead of an AND of tokens). Build it inside the repo; it uses `crates/argus-index` and
  `crates/argus-text`.
- `kq2.py`: K runner (`run <queries> <runs> <limit> <now>`, `ids <queries> <id> <now>`), port from `KPORT`.
- `spec.py`: spec vectors for K on a small index (exit 0 when all pass).
- `lid.py`: language-ID sample bench (CLD2, fastText lid.176, lingua); prints counts only.
- Queries: `../jk/queries.jsonl` (author placeholder replaced with the most frequent author at run time).
