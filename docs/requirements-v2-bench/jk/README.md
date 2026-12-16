# J vs K bench (docs/requirements-v2.md §7.5)

- `jtool/`: standalone crate (path deps on this repo's argus-index and argus-text; build with
  `ARGUS_UNIDIC_ARCHIVE=<lindera-unidic-7.3.0.zip>`). `export <gen> <dir>` writes OpenSearch bulk
  files of the alive documents; `run <gen> queries.jsonl <runs> <limit> <now>` measures J;
  `ids <gen> queries.jsonl <id> <now>` lists J's match set.
- `os/`: OpenSearch 3.10.1 image with analysis-kuromoji and analysis-icu, and the index settings.
- `load.sh` (8 parallel bulk posts), `kq.py` (K runner, same output as `jtool run`), `diff.py`
  (J-only / K-only samples; needs `kq_lib.py` = `kq.py` without `main`).
- `queries.jsonl`: the query set; the author key is replaced by a placeholder.
- Data: a copy of an index generation (deleted after the bench) and the K index built from it.
  The result files are not part of the public release. Post texts read in diff.py are not kept.
