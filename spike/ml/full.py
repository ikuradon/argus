"""Embed an ordered corpus and write exact cosine top 10 for the evaluation queries."""

import argparse
from itertools import islice
import json
import os
from pathlib import Path
import time

import numpy as np
import yaml

from embed import DOCUMENT, QUERY, Encoder, dump, sha256
from sample import events


def exact_top(scores, ids, k):
  split = len(scores) - k
  cutoff = np.partition(scores, split)[split]
  above = np.flatnonzero(scores > cutoff).tolist()
  at = sorted(np.flatnonzero(scores == cutoff), key=lambda n: ids[n])
  return sorted(above + at[: k - len(above)], key=lambda n: (-scores[n], ids[n]))


def main():
  parser = argparse.ArgumentParser(description=__doc__)
  parser.add_argument("corpus", type=Path)
  parser.add_argument("ids", type=Path)
  parser.add_argument("queries", type=Path)
  parser.add_argument("model", type=Path)
  parser.add_argument("tokenizer", type=Path)
  parser.add_argument("work", type=Path)
  parser.add_argument("result", type=Path)
  parser.add_argument("--threads", required=True, type=int)
  parser.add_argument("--count", type=int)
  parser.add_argument("--chunk", type=int, default=2048)
  parser.add_argument("--batch", type=int, default=32)
  parser.add_argument("--max-tokens", type=int, default=128)
  args = parser.parse_args()
  if len(os.sched_getaffinity(0)) != args.threads:
    raise ValueError("taskset affinity must match ORT intra-op threads")
  ids = args.ids.read_text().splitlines()[: args.count]
  if len(ids) < 10:
    raise ValueError("at least 10 documents are required")
  questions = yaml.safe_load(args.queries.read_text())["queries"]
  args.work.mkdir(parents=True, exist_ok=True)
  state = args.work / "state.json"
  model_hash = sha256(args.model)
  config = dict(
    corpus_ids_sha256=sha256(args.ids),
    corpus_zstd_sha256=sha256(args.corpus),
    model_sha256=model_hash,
    tokenizer_sha256=sha256(args.tokenizer),
    queries_sha256=sha256(args.queries),
    count=len(ids),
    chunk=args.chunk,
    batch=args.batch,
    max_tokens=args.max_tokens,
    threads=args.threads,
    affinity=sorted(os.sched_getaffinity(0)),
  )
  encoder = Encoder(args.model, args.tokenizer, args.threads, args.max_tokens)
  query_vectors = encoder.encode([QUERY + row["q"] for row in questions], args.batch)
  documents_file = args.work / "documents.npy"
  kind_file = args.work / "kinds.npy"
  time_file = args.work / "timestamps.npy"
  offset = 0
  total_s = 0
  if state.is_file():
    saved = json.loads(state.read_text())
    if saved["config"] != config:
      raise ValueError("checkpoint configuration mismatch")
    offset, total_s = saved["rows"], saved["document_s"]
    docs, kinds, timestamps = (np.load(p, mmap_mode="r+") for p in (documents_file, kind_file, time_file))
  else:
    docs = np.lib.format.open_memmap(
      documents_file, mode="w+", dtype=np.float32, shape=(len(ids), query_vectors.shape[1])
    )
    kinds = np.lib.format.open_memmap(kind_file, mode="w+", dtype=np.int32, shape=(len(ids),))
    timestamps = np.lib.format.open_memmap(time_file, mode="w+", dtype=np.int64, shape=(len(ids),))
  stream = islice(events(args.corpus), offset, len(ids))
  for cursor in range(offset, len(ids), args.chunk):
    end = min(cursor + args.chunk, len(ids))
    rows = list(islice(stream, end - cursor))
    if [row["id"] for row in rows] != ids[cursor:end]:
      raise ValueError("corpus order differs from ID manifest")
    started = time.perf_counter()
    docs[cursor:end] = encoder.encode([DOCUMENT + row["content"] for row in rows], args.batch)
    total_s += time.perf_counter() - started
    kinds[cursor:end] = [row["kind"] for row in rows]
    timestamps[cursor:end] = [row["created_at"] for row in rows]
    for matrix in (docs, kinds, timestamps):
      matrix.flush()
    pending = state.with_suffix(".part")
    dump(pending, {"config": config, "rows": end, "document_s": total_s})
    pending.replace(state)
    print(json.dumps({"rows": end, "document_s": total_s}), flush=True)
  np.save(args.work / "queries.npy", query_vectors, allow_pickle=False)
  scores = query_vectors @ docs.T
  results = {}
  for question, values in zip(questions, scores):
    results[question["id"]] = [{"id": ids[index], "cos": float(values[index])} for index in exact_top(values, ids, 10)]
  dump(
    args.result,
    {
      "config": config,
      "dimensions": query_vectors.shape[1],
      "document_s": total_s,
      "documents_per_s": len(ids) / total_s,
      "scope": "all corpus kinds",
      "top10": results,
    },
  )


if __name__ == "__main__":
  main()
