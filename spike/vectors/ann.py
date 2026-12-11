"""Compare mmap-backed USearch HNSW and Faiss IVF-PQ with exact cosine."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import nullcontext
import json
import os
from pathlib import Path
import resource
import subprocess
import time

import faiss
import numpy as np
import usearch
from usearch.index import Index


CONNECTIVITY = 16
EF_CONSTRUCTION = 128
EF_SEARCH = 128
NLIST = 512
NPROBE = 32
PQ_M = 32
EXACT_LIMIT = 50_000
MAX_OVERFETCH = 1600


def measurement(values):
  return {"p50_ms": float(np.percentile(values, 50)), "p95_ms": float(np.percentile(values, 95)), "latency_ms": values}


def rss():
  for line in Path("/proc/self/status").read_text().splitlines():
    if line.startswith("VmRSS:"):
      return int(line.split()[1]) / 1024
  raise RuntimeError("missing VmRSS")


def peak_rss():
  return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024


def dump(path, payload):
  path.write_text(json.dumps(payload, indent=2, allow_nan=False) + "\n")


def build(args):
  vectors = np.load(args.input / "documents.npy", mmap_mode="r")
  rows, dimensions = vectors.shape
  rss_before = rss()
  started = time.perf_counter()
  training_s = 0
  if args.method == "ivfpq":
    faiss.omp_set_num_threads(args.threads)
    index = faiss.IndexIVFPQ(faiss.IndexFlatL2(dimensions), dimensions, NLIST, PQ_M, 8)
    index.cp.seed = index.pq.cp.seed = 123
    index.cp.niter = index.pq.cp.niter = 12
    rng = np.random.default_rng(123)
    training = vectors[rng.choice(rows, min(rows, 32_768), replace=False)]
    index.train(training)
    training_s = time.perf_counter() - started
    del training
    index.add(vectors)
    build_s = time.perf_counter() - started
    faiss.write_index(index, str(args.index))
  else:
    index = Index(
      ndim=dimensions,
      metric="cos",
      dtype=args.method,
      connectivity=CONNECTIVITY,
      expansion_add=EF_CONSTRUCTION,
      expansion_search=EF_SEARCH,
      enable_key_lookups=False,
    )
    index.add(np.arange(rows, dtype=np.uint64), vectors, threads=args.threads)
    build_s = time.perf_counter() - started
    index.save(args.index)
  return {
    "rows": rows,
    "dimensions": dimensions,
    "training_s": training_s,
    "build_s": build_s,
    "save_s": time.perf_counter() - started - build_s,
    "bytes": args.index.stat().st_size,
    "rss_before_mib": rss_before,
    "build_peak_rss_mib": peak_rss(),
  }


def recall(found, truth, scores, k):
  found = found[:k]
  threshold = scores[truth[k - 1]]
  return (len(set(found) & set(truth[:k])) / k, sum(scores[row] >= threshold - 1e-6 for row in found if row >= 0) / k)


def evaluate(search, queries, threads, rounds, scores, truths, k):
  def one(row):
    start = time.perf_counter_ns()
    found = search(queries[row])
    return (time.perf_counter_ns() - start) / 1e6, found, row

  expected = list(range(len(queries))) * rounds
  manager = (
    ThreadPoolExecutor(threads, initializer=lambda: faiss.omp_set_num_threads(1)) if threads > 1 else nullcontext()
  )
  started = time.perf_counter()
  with manager as pool:
    runs = list(map(one, expected) if pool is None else pool.map(one, expected))
  elapsed = time.perf_counter() - started
  result = measurement([latency for latency, _, _ in runs])
  strict, ties = zip(*(recall(found, truths[row], scores[row], k) for _, found, row in runs))
  result.update(
    queries_per_s=len(runs) / elapsed,
    recall=float(np.mean(strict)),
    recall_tie_aware=float(np.mean(ties)),
    short=sum(len(found) < k for _, found, _ in runs),
  )
  return result


def exact_truth(vectors, queries, eligible):
  visible = np.flatnonzero(eligible)
  scores = queries @ vectors.T
  scores[:, ~eligible] = -np.inf
  best = []
  for row in scores:
    cutoff = np.partition(row, len(vectors) - 100)[len(vectors) - 100]
    above = np.flatnonzero(row > cutoff)
    at = visible[row[visible] == cutoff][: 100 - len(above)]
    candidates = np.concatenate((above, at))
    best.append(candidates[np.lexsort((candidates, -row[candidates]))])
  return scores, best


def search(args):
  faiss.omp_set_num_threads(1)
  base_rss = rss()
  opened = time.perf_counter()
  if args.method == "ivfpq":
    index = faiss.read_index(str(args.index), faiss.IO_FLAG_MMAP | faiss.IO_FLAG_READ_ONLY)

    def searcher(query, k, selector=None):
      params = faiss.SearchParametersIVF(nprobe=NPROBE, sel=selector)
      found = index.search(query[None], k, params=params)[1][0]
      return found[found >= 0]
  else:
    index = Index(path=args.index, view=True, enable_key_lookups=False)
    index.expansion_search = EF_SEARCH

    def searcher(query, k, selector=None):
      return index.search(query, count=k, threads=1).keys.astype(np.int64)

  open_s = time.perf_counter() - opened
  open_rss = rss()
  queries = np.load(args.input / "queries.npy")
  for query in queries:
    searcher(query, 100)
  warm_rss = rss()
  vectors = np.load(args.input / "documents.npy", mmap_mode="r")
  kinds = np.load(args.input / "kinds.npy")
  timestamps = np.load(args.input / "timestamps.npy")
  all_rows = np.ones(len(vectors), dtype=bool)
  unfiltered_scores, unfiltered_truths = exact_truth(vectors, queries, all_rows)
  search_result = {}
  for threads in (1, 4):
    search_result[threads] = {
      k: evaluate(lambda query: searcher(query, k), queries, threads, 3, unfiltered_scores, unfiltered_truths, k)
      for k in (10, 100)
    }
  del unfiltered_scores
  broad = (kinds == 1) & (timestamps <= np.median(timestamps))
  broad_scores, broad_truths = exact_truth(vectors, queries, broad)

  def postfilter(query):
    for k in (100, 200, 400, 800, MAX_OVERFETCH):
      found = searcher(query, k)
      accepted = found[broad[found]]
      if len(accepted) >= 100:
        return accepted[:100]
    return accepted

  filter_result = {
    "broad_n": int(broad.sum()),
    "postfilter": evaluate(postfilter, queries, 1, 3, broad_scores, broad_truths, 100),
  }
  if args.method == "ivfpq":
    bitmap = np.packbits(broad, bitorder="little")
    selector = faiss.IDSelectorBitmap(bitmap.size, faiss.swig_ptr(bitmap))
    filter_result["ivf_selector"] = evaluate(
      lambda query: searcher(query, 100, selector), queries, 1, 3, broad_scores, broad_truths, 100
    )
  elif args.native_filter:
    allowed = json.dumps({"queries": queries.tolist(), "eligible": broad.tolist(), "expansion_search": EF_SEARCH})
    raw = subprocess.run(
      [args.native_filter, args.index, args.method],
      input=allowed,
      text=True,
      stdout=subprocess.PIPE,
      check=True,
    )
    runs = json.loads(raw.stdout)
    strict, ties = zip(*(recall(r["keys"], broad_truths[r["row"]], broad_scores[r["row"]], 100) for r in runs))
    filter_result["hnsw_native"] = {
      **measurement([r["latency_ms"] for r in runs]),
      "recall": float(np.mean(strict)),
      "recall_tie_aware": float(np.mean(ties)),
      "short": sum(len(r["keys"]) < 100 for r in runs),
    }
  narrow = np.flatnonzero(broad)[:EXACT_LIMIT]
  exact_times = []
  for query in queries:
    start = time.perf_counter_ns()
    scores = vectors[narrow] @ query
    np.argpartition(scores, len(scores) - 100)[-100:]
    exact_times.append((time.perf_counter_ns() - start) / 1e6)
  filter_result["exact"] = {"candidates": len(narrow), **measurement(exact_times)}
  return {
    "vectors": len(vectors),
    "dimensions": vectors.shape[1],
    "queries": len(queries),
    "open_mode": "memory-mapped",
    "open_s": open_s,
    "rss_before_mib": base_rss,
    "rss_open_mib": open_rss,
    "rss_after_warmup_mib": warm_rss,
    "unfiltered": search_result,
    "filtered": filter_result,
  }


def main():
  parser = argparse.ArgumentParser(description=__doc__)
  parser.add_argument("phase", choices=("build", "search"))
  parser.add_argument("method", choices=("i8", "f16", "ivfpq"))
  parser.add_argument("input", type=Path)
  parser.add_argument("index", type=Path)
  parser.add_argument("output", type=Path)
  parser.add_argument("--threads", type=int, default=4)
  parser.add_argument("--native-filter", type=Path)
  args = parser.parse_args()
  if len(os.sched_getaffinity(0)) != args.threads:
    raise ValueError("taskset affinity must match the benchmark's CPU count")
  result = (build if args.phase == "build" else search)(args)
  result.update(
    method=args.method,
    input=str(args.input),
    affinity=sorted(os.sched_getaffinity(0)),
    build_threads=args.threads,
    usearch=usearch.__version__,
    faiss=faiss.__version__,
    parameters=dict(
      m=CONNECTIVITY,
      ef_construction=EF_CONSTRUCTION,
      ef_search=EF_SEARCH,
      nlist=NLIST,
      nprobe=NPROBE,
      pq_m=PQ_M,
      pq_bits=8,
      max_overfetch=MAX_OVERFETCH,
    ),
  )
  dump(args.output, result)


if __name__ == "__main__":
  main()
