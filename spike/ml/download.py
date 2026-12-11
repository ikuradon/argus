import argparse
import json
from pathlib import Path

from huggingface_hub import snapshot_download


def main():
  parser = argparse.ArgumentParser()
  parser.add_argument("directory", type=Path)
  parser.add_argument("sizes", nargs="*")
  parser.add_argument("--onnx", action="store_true")
  args = parser.parse_args()
  models = json.loads(Path(__file__).with_name("models.json").read_text())

  def download(size):
    if args.onnx:
      if "onnx_revision" in models[size]:
        snapshot_download(
          f"onnx-community/ruri-v3-{size}-ONNX",
          revision=models[size]["onnx_revision"],
          allow_patterns=["onnx/model.onnx", "onnx/model_int8.onnx"],
          local_dir=args.directory / size,
        )
      return
    snapshot_download(
      f"cl-nagoya/ruri-v3-{size}",
      revision=models[size]["revision"],
      allow_patterns=["*.json", "model.safetensors", "tokenizer.model"],
      ignore_patterns=["results*/**"],
      local_dir=args.directory / size / "source",
    )

  for size in args.sizes or models:
    download(size)


if __name__ == "__main__":
  main()
