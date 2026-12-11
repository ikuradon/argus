# Evaluation

This directory holds the public part of the search evaluation:

- `queries.yaml`: the 40 evaluation queries and their intents.
- `judging-guide.md`: how a blind judgement is made.
- `fetch/`: the script that fetches a corpus from a public relay and writes its ID list and
  manifest.

The evaluation dataset is not published. The release leaves out the event ID list of the
200,000-event corpus (`corpus-ids.txt`), the corpus fingerprint (`manifest.sha256`), the
known-item questions (`known-items.yaml`), the blind pools, and the per-event judgements and
labels. Only the methodology and the aggregate results in `docs/` are public.

To rerun an evaluation, fetch your own corpus of 200,000 events with `fetch/corpus.py` (the
scripts check that size). Keep the ID list, the manifest and your own known items beside the
corpus (for example in `data/eval/`), not in the repository:

- `spike/eval/run.sh` reads the known items from `$ARGUS_EVAL_DATA/known-items.yaml`, or from
  `ARGUS_KNOWN_ITEMS`.
- `tools/prepare-s3-measurements CORPUS_DIRECTORY WORK_DIRECTORY` expects `events.jsonl.zst`,
  `manifest.sha256`, `corpus-ids.txt` and `known-items.yaml` in `CORPUS_DIRECTORY`.

Results on a different corpus are not comparable with the numbers in the reports.
