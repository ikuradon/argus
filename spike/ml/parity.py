"""Generate independent CPU outputs for tokenizer and embedding parity."""

import argparse
from pathlib import Path

import numpy as np

from embed import DOCUMENT, QUERY, Encoder, dump, read_sample, sha256


def main():
  parser = argparse.ArgumentParser(description=__doc__)
  parser.add_argument("size_directory", type=Path)
  parser.add_argument("sample", type=Path)
  parser.add_argument("queries", type=Path)
  parser.add_argument("output", type=Path)
  parser.add_argument("--backend", choices=("torch", "fp32", "int8"), required=True)
  parser.add_argument("--onnx", type=Path)
  parser.add_argument("--threads", type=int, default=4)
  parser.add_argument("--count", type=int, default=256)
  args = parser.parse_args()
  import yaml

  rows = read_sample(args.sample)[: args.count]
  queries = yaml.safe_load(args.queries.read_text())["queries"]
  texts = [DOCUMENT + row["content"] for row in rows] + [QUERY + row["q"] for row in queries]
  ids = [row["id"] for row in rows] + [row["id"] for row in queries]
  tokenizer = args.size_directory / "source/tokenizer.json"
  batch = 32
  if args.backend == "torch":
    from sentence_transformers import SentenceTransformer
    import torch

    torch.set_num_threads(args.threads)
    source = args.size_directory / "source"
    reference = SentenceTransformer(
      str(source),
      local_files_only=True,
      device="cpu",
      model_kwargs={"attn_implementation": "eager"},
    )
    reference[0].auto_model.config.reference_compile = False
    reference.max_seq_length = 128
    vectors = reference.encode(texts, batch_size=batch, normalize_embeddings=True, show_progress_bar=False)
    tokens = []
    for cursor in range(0, len(texts), batch):
      features = reference.tokenize(texts[cursor : cursor + batch])
      tokens.extend(row[mask.bool()].tolist() for row, mask in zip(features["input_ids"], features["attention_mask"]))
    model = source / "model.safetensors"
  else:
    filename = "model.onnx" if args.backend == "fp32" else "model_int8.onnx"
    model = args.onnx or args.size_directory / "onnx" / filename
    encoder = Encoder(model, tokenizer, args.threads, 128)
    tokens = encoder.tokenize(texts)
    vectors = encoder.encode(texts, batch)
  args.output.mkdir(parents=True, exist_ok=True)
  np.save(args.output / "vectors.npy", vectors, allow_pickle=False)
  dump(
    args.output / "run.json",
    {
      "ids": ids,
      "tokens": tokens,
      "backend": args.backend,
      "threads": args.threads,
      "model_sha256": sha256(model),
      "tokenizer_sha256": sha256(tokenizer),
      "sample_sha256": sha256(args.sample),
      "queries_sha256": sha256(args.queries),
      "max_tokens": 128,
      "vector_file": "vectors.npy",
    },
  )
  if args.backend == "fp32" and args.threads == 4:
    dump(args.output / "rust-input.json", {"ids": ids, "texts": texts})


if __name__ == "__main__":
  main()
