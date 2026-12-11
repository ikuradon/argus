"""Build the fixed 2,000-event sample without moving authors, tags or signatures."""

import argparse
import hashlib
import heapq
import io
import json
from pathlib import Path

import zstandard


def events(path):
  with path.open("rb") as file, zstandard.ZstdDecompressor().stream_reader(file) as stream:
    with io.TextIOWrapper(stream, encoding="utf-8") as lines:
      for line in lines:
        yield json.loads(line)


def main():
  parser = argparse.ArgumentParser(description=__doc__)
  parser.add_argument("corpus", type=Path)
  parser.add_argument("output", type=Path)
  args = parser.parse_args()
  chosen = heapq.nsmallest(
    2000,
    events(args.corpus),
    key=lambda event: hashlib.sha256(b"argus-s0a-v1" + bytes.fromhex(event["id"])).digest(),
  )
  if len(chosen) != 2000:
    raise ValueError("sample needs 2000 events")
  with args.output.open("w", encoding="utf-8") as out:
    for event in chosen:
      out.write(json.dumps({"id": event["id"], "content": event["content"]}, ensure_ascii=False) + "\n")


if __name__ == "__main__":
  main()
