"""Port of the S0a CPU benchmark and paired embedding checks."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import time

import numpy as np
import onnxruntime
import tokenizers
import yaml

from embed import DOCUMENT, QUERY, Encoder, dump, percentiles, rss_mib, sha256


INPUT = Path("/input")
OUTPUT = Path("/output")
BATCH = 32
MAX_TOKENS = 128


def inputs(docs, queries):
  with (INPUT / "sample.jsonl").open(encoding="utf-8") as stream:
    texts = [DOCUMENT + json.loads(line)["content"] for line in stream]
  with (INPUT / "queries.yaml").open(encoding="utf-8") as stream:
    questions = [QUERY + row["q"] for row in yaml.safe_load(stream)["queries"]]
  if len(texts) != 512 or len(questions) != 40:
    raise ValueError("input counts differ from the fixed corpus")
  return texts[:docs], questions[:queries]


def benchmark(encoder, docs, questions):
  encoder.encode(docs[:BATCH], BATCH)
  encoder.encode(questions[:1], 1)
  started = time.perf_counter()
  encoder.encode(docs, BATCH)
  document_s = time.perf_counter() - started
  latency = []
  for question in questions:
    started = time.perf_counter_ns()
    encoder.encode([question], 1)
    latency.append((time.perf_counter_ns() - started) / 1e6)
  encoder.tokenizer.no_truncation()
  doc_lengths = [len(x) for x in encoder.tokenize(docs)]
  query_lengths = [len(x) for x in encoder.tokenize(questions)]
  return {
    "docs": len(docs),
    "queries": len(questions),
    "document_batch": BATCH,
    "document_s": document_s,
    "documents_per_s": len(docs) / document_s,
    "query_latency_ms": percentiles(latency),
    "query_latency_samples_ms": latency,
    "document_raw_tokens": percentiles(doc_lengths),
    "query_raw_tokens": percentiles(query_lengths),
    "documents_truncated": sum(x > MAX_TOKENS for x in doc_lengths),
    "queries_truncated": sum(x > MAX_TOKENS for x in query_lengths),
  }


def vectors(encoder, docs, questions):
  # Fixed contiguous groups let the smoke run reproduce the full run's first group.
  document_vectors = np.concatenate([encoder.encode(docs[i : i + BATCH], BATCH) for i in range(0, len(docs), BATCH)])
  query_vectors = encoder.encode(questions, 1)

  def token_digest(rows):
    return hashlib.sha256(json.dumps(encoder.tokenize(rows), separators=(",", ":")).encode()).hexdigest()

  return {
    "docs": document_vectors,
    "queries": query_vectors,
    "documents_tokens_sha256": np.array(token_digest(docs)),
    "queries_tokens_sha256": np.array(token_digest(questions)),
  }


def compare(docs_count, queries_count):
  pairs = {
    "production_fp32_vs_int8": ("current-fp32", "current-int8"),
    "production_fp32_vs_dev_fp32": ("current-fp32", "dev-fp32"),
    "production_int8_vs_dev_int8": ("current-int8", "dev-int8"),
    "dev_fp32_vs_int8": ("dev-fp32", "dev-int8"),
  }
  files = {
    key: np.load((INPUT / "reference" if key.startswith("dev-") else OUTPUT) / f"{key}.npz", allow_pickle=False)
    for key in {v for pair in pairs.values() for v in pair}
  }
  report = {}
  for label, (left, right) in pairs.items():
    groups = {}
    for group, count, hash_key in [
      ("docs", docs_count, "documents_tokens_sha256"),
      ("queries", queries_count, "queries_tokens_sha256"),
    ]:
      a = files[left][group][:count].astype(np.float64)
      b = files[right][group][:count].astype(np.float64)
      expected = 256 if group == "docs" else 40
      if a.shape != b.shape or a.shape[0] != count or not np.isfinite([a, b]).all():
        raise ValueError("invalid embeddings")
      if count == expected and files[left][hash_key] != files[right][hash_key]:
        raise ValueError("embedding input tokens differ")
      norms = np.linalg.norm(a, axis=1) * np.linalg.norm(b, axis=1)
      if np.any(norms <= 0):
        raise ValueError("zero embedding norm")
      cosine = np.clip(np.einsum("ij,ij->i", a, b) / norms, -1.0, 1.0)
      groups[group] = {
        "count": count,
        "mean": float(cosine.mean()),
        **percentiles(cosine),
        "below_0_999": int((cosine < 0.999).sum()),
        "bit_equal_rows": int(np.all(a == b, axis=1).sum()),
      }
    report[label] = groups
  return report


def main():
  parser = argparse.ArgumentParser()
  parser.add_argument("operation", choices=("benchmark", "vectors", "compare"))
  parser.add_argument("--size", choices=("30m", "310m"), default="310m")
  parser.add_argument("--precision", choices=("fp32", "int8"), default="fp32")
  parser.add_argument("--threads", type=int, required=True)
  parser.add_argument("--docs", type=int, required=True)
  parser.add_argument("--queries", type=int, required=True)
  parser.add_argument("--label", required=True)
  args = parser.parse_args()
  if len(os.sched_getaffinity(0)) != args.threads:
    raise ValueError("affinity differs from configured ORT threads")
  if args.operation == "compare":
    dump(OUTPUT / f"{args.label}.json", compare(args.docs, args.queries))
    return
  docs, questions = inputs(args.docs, args.queries)
  model = INPUT / "models" / args.size / f"{args.precision}.onnx"
  tokenizer = INPUT / "models" / args.size / "tokenizer.json"
  encoder = Encoder(model, tokenizer, args.threads, MAX_TOKENS)
  if args.operation == "benchmark":
    result = benchmark(encoder, docs, questions)
  else:
    result = vectors(encoder, docs, questions)
    np.savez(OUTPUT / f"{args.label}.npz", **result)
    result = {"docs": len(docs), "queries": len(questions), "dimensions": result["docs"].shape[1]}
  dump(
    OUTPUT / f"{args.label}.json",
    {
      **result,
      "threads": args.threads,
      "inter_op_threads": 1,
      "max_tokens": MAX_TOKENS,
      "peak_rss_mib": rss_mib(),
      "affinity": sorted(os.sched_getaffinity(0)),
      "onnxruntime": onnxruntime.__version__,
      "tokenizers": tokenizers.__version__,
      "numpy": np.__version__,
    },
  )


if __name__ == "__main__":
  main()
