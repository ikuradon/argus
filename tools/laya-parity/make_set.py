"""Build the Laya parity input (design §10): real posts of real length plus the edge cases.

Usage: python -I make_set.py EVENTS_JSONL_ZST OUT_JSONL [--posts N]
Writes one {"text": ...} line per case and prints counts only (no text).
"""

import argparse
import io
import json
import random
import subprocess
import sys

TEXT_KINDS = {1, 20, 42, 1111, 30023}


def edge_cases(long_posts, articles):
  cases = [
    "",
    " ",
    "\n\t  \n",
    "😀",
    "😀😀😀🎉🎉",
    "👨‍👩‍👧‍👦🏳️‍🌈",
    "草",
    "hello 世界 مرحبا Привет 안녕 नमस्ते",
    'quote " backslash \\ tab \t newline \n control \u0001 del \u007f',
    "<mask> in the post <mask>",
    "nostr:npub1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq https://example.com/a.png #tag",
    "  ﻿ zero width​",
  ]
  # About 8k tokens: real long posts repeated.
  body = "\n".join(long_posts)
  while len(body) < 40000:
    body += "\n" + body
  cases.append(body[:40000])
  # A 64 KB article: real kind 30023 content concatenated, cut at a character boundary.
  article = "\n\n".join(articles)
  while len(article.encode()) < 65536:
    article += "\n\n" + article
  data = article.encode()[:65536]
  cases.append(data.decode("utf-8", errors="ignore"))
  return cases


def main():
  ap = argparse.ArgumentParser()
  ap.add_argument("events")
  ap.add_argument("out")
  ap.add_argument("--posts", type=int, default=2400)
  args = ap.parse_args()
  rng = random.Random(20261219)
  by_kind = {}
  raw = subprocess.run(["zstd", "-dc", args.events], check=True, capture_output=True).stdout
  for line in io.TextIOWrapper(io.BytesIO(raw), encoding="utf-8"):
    event = json.loads(line)
    if event["kind"] in TEXT_KINDS:
      by_kind.setdefault(event["kind"], []).append(event["content"])
  kind1 = by_kind.get(1, [])
  longest = [text for text in kind1 if len(text.encode()) > 4096]
  others = [text for kind in (20, 42, 1111) for text in by_kind.get(kind, [])]
  articles = by_kind.get(30023, [])
  chosen = rng.sample(kind1, min(args.posts, len(kind1)))
  chosen += longest
  chosen += rng.sample(others, min(300, len(others)))
  chosen += articles
  chosen += edge_cases(longest[:20], articles)
  with open(args.out, "w", encoding="utf-8") as out:
    for text in chosen:
      out.write(json.dumps({"text": text}, ensure_ascii=False) + "\n")
  stats = {
    "cases": len(chosen),
    "kind1_random": min(args.posts, len(kind1)),
    "kind1_over_4k_bytes": len(longest),
    "kinds_20_42_1111": min(300, len(others)),
    "kind30023": len(articles),
    "edge": len(edge_cases(longest[:20], articles)),
  }
  json.dump(stats, sys.stdout)
  sys.stdout.write("\n")


if __name__ == "__main__":
  main()
