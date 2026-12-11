"""Check per-event cosine for independent embedding runs, ignoring vector order."""

import argparse
import json
from pathlib import Path

import numpy as np

from embed import dump, percentiles


def cosine_stats(reference, candidate, threshold=0.999):
  reference = reference.astype(np.float64)
  candidate = candidate.astype(np.float64)
  if reference.ndim != 2 or reference.shape != candidate.shape or not len(reference):
    raise ValueError("vector shapes mismatch")
  denominator = np.linalg.norm(reference, axis=1) * np.linalg.norm(candidate, axis=1)
  if not np.isfinite(denominator).all() or (denominator == 0).any():
    raise ValueError("nonfinite or zero-norm vector")
  cosine = np.clip(np.einsum("nd,nd->n", reference, candidate) / denominator, -1, 1)
  bins = [-1.0, 0.90, 0.95, 0.98, 0.99, 0.995, 0.999, 0.9999, 1.0]
  return {
    "count": len(cosine),
    "minimum": float(cosine.min()),
    "mean": float(cosine.mean()),
    "percentiles": percentiles(cosine),
    "histogram_edges": bins,
    "histogram_counts": np.histogram(cosine, bins=bins)[0].tolist(),
    "threshold": threshold,
    "below_threshold": int((cosine < threshold).sum()),
    "pass": bool((cosine >= threshold).all()),
  }


def load_run(folder):
  metadata = json.loads((folder / "run.json").read_text())
  return metadata, np.load(folder / metadata["vector_file"], allow_pickle=False)


def main():
  parser = argparse.ArgumentParser(description=__doc__)
  parser.add_argument("reference", type=Path)
  parser.add_argument("candidate", type=Path)
  parser.add_argument("output", type=Path)
  parser.add_argument("--allow-model-difference", action="store_true")
  args = parser.parse_args()
  reference_meta, reference = load_run(args.reference)
  candidate_meta, candidate = load_run(args.candidate)
  keys = ["sample_sha256", "tokenizer_sha256", "max_tokens"]
  if not args.allow_model_difference:
    keys.append("model_sha256")
  if any(reference_meta[key] != candidate_meta[key] for key in keys):
    raise ValueError("run inputs differ")
  reference_ids, candidate_ids = reference_meta["ids"], candidate_meta["ids"]
  index = {event_id: i for i, event_id in enumerate(candidate_ids)}
  if (
    len(reference_ids) != len(set(reference_ids))
    or len(candidate_ids) != len(index)
    or set(reference_ids) != set(index)
    or len(reference) != len(reference_ids)
    or len(candidate) != len(candidate_ids)
  ):
    raise ValueError("event ID universe mismatch")
  stats = cosine_stats(reference, candidate[[index[event_id] for event_id in reference_ids]])
  stats["input_match"] = {key: reference_meta[key] for key in keys}
  dump(args.output, stats)
  raise SystemExit(0 if stats["pass"] else 2)


if __name__ == "__main__":
  main()
