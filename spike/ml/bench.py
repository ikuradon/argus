"""Measure warmed CPU throughput and end-to-end single-query latency."""

import argparse
import json
import os
from pathlib import Path
import platform
import time

import yaml

from embed import DOCUMENT, QUERY, Encoder, dump, percentiles, read_sample, rss_mib, sha256


def main():
  parser = argparse.ArgumentParser(description=__doc__)
  parser.add_argument("model", type=Path)
  parser.add_argument("tokenizer", type=Path)
  parser.add_argument("sample", type=Path)
  parser.add_argument("queries", type=Path)
  parser.add_argument("output", type=Path)
  parser.add_argument("--threads", required=True, type=int)
  parser.add_argument("--count", type=int, default=64)
  parser.add_argument("--batch", type=int, default=32)
  parser.add_argument("--max-tokens", type=int, default=128)
  parser.add_argument("--query-repeats", type=int, default=1)
  args = parser.parse_args()
  affinity = sorted(os.sched_getaffinity(0))
  if len(affinity) != args.threads:
    raise ValueError("taskset affinity must match ORT intra-op threads")
  docs = [DOCUMENT + r["content"] for r in read_sample(args.sample)[: args.count]]
  questions = [QUERY + row["q"] for row in yaml.safe_load(args.queries.read_text())["queries"]]
  encoder = Encoder(args.model, args.tokenizer, args.threads, args.max_tokens)
  encoder.encode(docs[: args.batch], args.batch)
  encoder.encode(questions[:1], 1)
  start = time.perf_counter()
  vectors = encoder.encode(docs, args.batch)
  docs_s = time.perf_counter() - start
  latency = []
  for question in questions * args.query_repeats:
    start = time.perf_counter_ns()
    encoder.encode([question], 1)
    latency.append((time.perf_counter_ns() - start) / 1e6)
  encoder.tokenizer.no_truncation()
  raw_lengths = [len(ids) for ids in encoder.tokenize(docs)]
  query_lengths = [len(ids) for ids in encoder.tokenize(questions)]
  cpu = next(
    line.split(": ", 1)[1] for line in Path("/proc/cpuinfo").read_text().splitlines() if line.startswith("model name")
  )
  result = {
    "affinity": affinity,
    "threads": args.threads,
    "inter_op_threads": 1,
    "cpu": cpu,
    "kernel": platform.release(),
    "run_at_unix": time.time(),
    "sample_sha256": sha256(args.sample),
    "queries_sha256": sha256(args.queries),
    "model_sha256": sha256(args.model),
    "model_bytes": args.model.stat().st_size,
    "tokenizer_sha256": sha256(args.tokenizer),
    "dimensions": vectors.shape[1],
    "docs": len(docs),
    "document_batch": args.batch,
    "document_s": docs_s,
    "documents_per_s": len(docs) / docs_s,
    "query_latency_ms": percentiles(latency),
    "query_latency_samples_ms": latency,
    "max_tokens": args.max_tokens,
    "document_raw_tokens": percentiles(raw_lengths),
    "document_raw_token_counts": raw_lengths,
    "query_raw_tokens": percentiles(query_lengths),
    "query_raw_token_counts": query_lengths,
    "documents_truncated": sum(n > args.max_tokens for n in raw_lengths),
    "queries_truncated": sum(n > args.max_tokens for n in query_lengths),
    "peak_rss_mib": rss_mib(),
    "command": ["python", *os.sys.argv],
  }
  dump(args.output, result)
  print(json.dumps({k: result[k] for k in ("documents_per_s", "query_latency_ms", "peak_rss_mib")}), flush=True)


if __name__ == "__main__":
  main()
