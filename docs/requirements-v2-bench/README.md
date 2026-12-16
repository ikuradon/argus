# stdbench

Measures an Argus index with stock tantivy 0.27 parts only (TermQuery, BooleanQuery,
PhraseQuery; TopDocs by BM25 and by the `created_at` fast field). Used for
`docs/requirements-v2.md` §4.1.

    cp -al <data>/quote-bench/snapshots/1 <data>/stdbench-links   # Index::open_in_dir writes lock files
    cargo build --release      # standalone package, not a workspace member
    taskset -c 0-3 target/release/stdbench <data>/stdbench-links 20 > warm.tsv
    rm -rf <data>/stdbench-links

Index: a bench index of about 10M documents (the evaluation texts repeated 48 times, 24 segments).
Warm only, 1 discarded + 20 measured runs per row, host shared (load ~7 on 32 CPUs).
Not included: liveness/expiry filtering, stored reads, HTTP. Terms are written by hand
in the index's normalized form (text_std words, text_cjk bigrams with consecutive positions).

Second run (`ONLY=1`): the query shapes J would really use (ja+cjk sum, dis_max, expiry as MustNot range).
Without `ONLY` the binary runs these plus the single-field cases. The result files are not part of the
public release; `docs/requirements-v2.md` has the summaries.
