"""Record daily public post counts and full-corpus token lengths."""

import argparse
from collections import Counter
from datetime import datetime
from itertools import islice
from pathlib import Path
from zoneinfo import ZoneInfo

from tokenizers import Tokenizer

from embed import DOCUMENT, dump, percentiles, sha256
from sample import events


def main():
  parser = argparse.ArgumentParser(description=__doc__)
  parser.add_argument("corpus", type=Path)
  parser.add_argument("tokenizer", type=Path)
  parser.add_argument("output", type=Path)
  args = parser.parse_args()
  days = {}
  lengths = Counter()
  tokenizer = Tokenizer.from_file(str(args.tokenizer))
  tokenizer.no_padding()
  tokenizer.no_truncation()
  japan = ZoneInfo("Asia/Tokyo")
  stream = events(args.corpus)
  while rows := list(islice(stream, 1024)):
    for row in rows:
      day = datetime.fromtimestamp(row["created_at"], japan).date().isoformat()
      days.setdefault(day, Counter())[row["kind"]] += 1
    lengths.update(len(token.ids) for token in tokenizer.encode_batch([DOCUMENT + row["content"] for row in rows]))
  counts = sorted(days)
  complete = counts[1:-1]
  daily_posts = [sum(n for kind, n in days[day].items() if kind != 0) for day in complete]
  daily_kind_1 = [days[day][1] for day in complete]
  all_lengths = list(lengths.elements())
  dump(
    args.output,
    {
      "timezone": "Asia/Tokyo",
      "daily": {day: days[day] for day in counts},
      "complete_days": complete,
      "posts_per_day": dict(mean=sum(daily_posts) / len(complete), **percentiles(daily_posts)),
      "kind_1_per_day": dict(mean=sum(daily_kind_1) / len(complete), **percentiles(daily_kind_1)),
      "mean_days_per_month": 365.2425 / 12,
      "tokenizer_sha256": sha256(args.tokenizer),
      "token_length": percentiles(all_lengths),
      "token_length_counts": lengths,
      "count": len(all_lengths),
      "truncated": {cap: sum(n for length, n in lengths.items() if length > cap) for cap in (128, 256, 512)},
    },
  )


if __name__ == "__main__":
  main()
