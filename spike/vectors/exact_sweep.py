"""Time the C17 exact branch for different numbers of filtered candidates."""

import argparse
from pathlib import Path
import time

import numpy as np

from ann import dump, measurement


def main():
  parser = argparse.ArgumentParser(description=__doc__)
  parser.add_argument("root", type=Path)
  parser.add_argument("output", type=Path)
  parser.add_argument("dimensions", type=int, nargs="+")
  args = parser.parse_args()
  results = {}
  for dimensions in args.dimensions:
    directory = args.root / str(dimensions)
    vectors = np.load(directory / "documents.npy", mmap_mode="r")
    queries = np.load(directory / "queries.npy")
    kinds = np.load(directory / "kinds.npy")
    timestamps = np.load(directory / "timestamps.npy")
    broad = np.flatnonzero((kinds == 1) & (timestamps <= np.median(timestamps)))
    for count in (5_000, 10_000, 25_000, 50_000):
      selected = broad[:count]
      if len(selected) != count:
        raise ValueError("insufficient filtered candidates")
      latencies = []
      for query in queries:
        start = time.perf_counter_ns()
        scores = vectors[selected] @ query
        np.argpartition(scores, len(scores) - 100)[-100:]
        latencies.append((time.perf_counter_ns() - start) / 1e6)
      results.setdefault(dimensions, {})[count] = measurement(latencies)
  dump(args.output, results)


if __name__ == "__main__":
  main()
