"""Summarize the CPU comparison without publishing documents or token IDs."""

import argparse
import json
from pathlib import Path

import numpy as np

from compare import cosine_stats, load_run
from embed import dump
from full import exact_top


def main():
  parser = argparse.ArgumentParser(description=__doc__)
  parser.add_argument("runs", type=Path)
  parser.add_argument("output", type=Path)
  parser.add_argument("--top10", type=Path)
  args = parser.parse_args()
  reference_meta, reference = load_run(args.runs / "fp32-t4")
  summary = {
    "reference": {
      k: reference_meta[k]
      for k in ("backend", "threads", "max_tokens", "model_sha256", "tokenizer_sha256", "sample_sha256")
    }
  }
  for name in ("torch-t4", "fp32-t16", "int8-t4", "rust-t4", "all-reduced-t4", "matmul-reduced-t4"):
    if name == "rust-t4":
      path = args.runs / "rust-t4.json"
      if not path.is_file():
        continue
      metadata = json.loads(path.read_text())
      candidate = np.array(metadata["vectors"], dtype=np.float32)
    else:
      folder = args.runs / name
      if not (folder / "run.json").is_file():
        continue
      metadata, candidate = load_run(folder)
    if metadata["ids"] != reference_meta["ids"] or len(metadata["tokens"]) != len(reference):
      raise ValueError("parity sample differs")
    summary[name] = cosine_stats(reference, candidate)
    token_match = np.array([a == b for a, b in zip(metadata["tokens"], reference_meta["tokens"])])
    summary[name]["tokens_equal_rows"] = int(token_match.sum())
    if token_match.any() and not token_match.all():
      summary[name]["same_tokens_cosine"] = cosine_stats(reference[token_match], candidate[token_match])
    summary[name]["threads"] = metadata["threads"]
  dump(args.output, summary)
  if args.top10:
    ids = reference_meta["ids"]
    split = len(ids) - 40
    top = {}
    for query_id, scores in zip(ids[split:], reference[split:] @ reference[:split].T):
      top[query_id] = [{"id": ids[row], "cos": float(scores[row])} for row in exact_top(scores, ids[:split], 10)]
    dump(
      args.top10,
      {
        "sample_count": split,
        "sample_sha256": reference_meta["sample_sha256"],
        "model_sha256": reference_meta["model_sha256"],
        "queries_sha256": reference_meta["queries_sha256"],
        "max_tokens": reference_meta["max_tokens"],
        "top10": top,
      },
    )


if __name__ == "__main__":
  main()
