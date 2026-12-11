"""Prepare a corpus-derived load test independent of slow model inference."""

import argparse
from itertools import islice
import json
from pathlib import Path
import sys

import numpy as np
from sklearn.feature_extraction.text import HashingVectorizer
import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "ml"))
from sample import events


def vectorize(hasher, texts):
  dense = hasher.transform(texts).toarray()
  dense[~dense.any(axis=1), 0] = 1
  return dense


def main():
  parser = argparse.ArgumentParser(description=__doc__)
  parser.add_argument("corpus", type=Path)
  parser.add_argument("ids", type=Path)
  parser.add_argument("queries", type=Path)
  parser.add_argument("directory", type=Path)
  parser.add_argument("dimensions", type=int, nargs="+")
  args = parser.parse_args()
  ids = args.ids.read_text().splitlines()
  questions = yaml.safe_load(args.queries.read_text())["queries"]
  outputs = {}
  for dimensions in args.dimensions:
    folder = args.directory / str(dimensions)
    folder.mkdir(parents=True, exist_ok=True)
    hasher = HashingVectorizer(
      analyzer="char",
      ngram_range=(2, 3),
      n_features=dimensions,
      alternate_sign=True,
      dtype=np.float32,
    )
    arrays = [
      np.lib.format.open_memmap(folder / f"{name}.npy", mode="w+", dtype=dtype, shape=shape)
      for name, dtype, shape in (
        ("documents", np.float32, (len(ids), dimensions)),
        ("kinds", np.int32, (len(ids),)),
        ("timestamps", np.int64, (len(ids),)),
      )
    ]
    np.save(folder / "queries.npy", vectorize(hasher, [row["q"] for row in questions]))
    outputs[dimensions] = (hasher, arrays)
  stream = events(args.corpus)
  for cursor in range(0, len(ids), 2048):
    rows = list(islice(stream, 2048))
    if [row["id"] for row in rows] != ids[cursor : cursor + len(rows)] or not rows:
      raise ValueError("corpus order differs from the ID manifest")
    texts = [row["content"][:512] for row in rows]
    for hasher, (docs, kinds, timestamps) in outputs.values():
      end = cursor + len(rows)
      docs[cursor:end] = vectorize(hasher, texts)
      kinds[cursor:end] = [row["kind"] for row in rows]
      timestamps[cursor:end] = [row["created_at"] for row in rows]
  for _, arrays in outputs.values():
    for array in arrays:
      array.flush()
  print(json.dumps({"rows": len(ids), "dimensions": args.dimensions, "input": "character 2–3-gram hashing"}))


if __name__ == "__main__":
  main()
