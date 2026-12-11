"""Stage the fixed public-event input and verify ONNX files against S0a."""

import argparse
import hashlib
from itertools import islice
import json
from pathlib import Path
import shutil
import subprocess


HERE = Path(__file__).resolve().parent


def sha256(path):
  with path.open("rb") as handle:
    return hashlib.file_digest(handle, "sha256").hexdigest()


def prepare(data, bundle):
  pins = json.loads((HERE / "model-sha256.json").read_text())
  for name, expected in pins.items():
    relative = Path(name)
    filename = relative.name
    source = (
      relative.parent
      / {
        "fp32.onnx": "onnx/model.onnx",
        "int8.onnx": "onnx/model_int8.onnx",
        "tokenizer.json": "source/tokenizer.json",
      }[filename]
    )
    output = bundle / name
    output.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(data / source, output)
    if sha256(output) != expected:
      raise ValueError(f"S0a checksum mismatch for {name}")
  with (data / "eval/sample-2000.jsonl").open(encoding="utf-8") as source:
    rows = [json.loads(line) for line in islice(source, 512)]
  if len(rows) != 512 or len({row["id"] for row in rows}) != 512:
    raise ValueError("expected 512 distinct sampled documents")
  with (bundle / "sample.jsonl").open("w", encoding="utf-8") as output:
    for row in rows:
      print(json.dumps({"content": row["content"]}, ensure_ascii=False), file=output)
  shutil.copyfile(HERE.parent.parent / "eval/queries.yaml", bundle / "queries.yaml")


def manifest(bundle, image):
  assets = {
    path.relative_to(bundle).as_posix(): sha256(path)
    for path in sorted(bundle.rglob("*"))
    if path.is_file() and path.name != "manifest.json"
  }
  runtime = subprocess.check_output(["docker", "image", "inspect", image, "--format", "{{.Id}}"], text=True).strip()
  (bundle / "manifest.json").write_text(
    json.dumps({"sha256": assets, "image": image, "image_id": runtime}, indent=2) + "\n"
  )


if __name__ == "__main__":
  parser = argparse.ArgumentParser()
  commands = parser.add_subparsers(dest="command", required=True)
  staging = commands.add_parser("prepare")
  staging.add_argument("data", type=Path)
  staging.add_argument("bundle", type=Path)
  packaging = commands.add_parser("manifest")
  packaging.add_argument("bundle", type=Path)
  packaging.add_argument("image")
  args = parser.parse_args()
  if args.command == "prepare":
    prepare(args.data, args.bundle)
  else:
    manifest(args.bundle, args.image)
