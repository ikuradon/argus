"""Compare the Rust and the official answers of the Laya parity input (design §10).

Usage: python -I compare.py REFERENCE RUST [--bound 1e-3]
Prints counts and maxima only (no text). Exit 1 when a row's tokens differ or max |dP| >= bound.
"""

import argparse
import json
import sys


def main():
  ap = argparse.ArgumentParser()
  ap.add_argument("reference")
  ap.add_argument("rust")
  ap.add_argument("--bound", type=float, default=1e-3)
  args = ap.parse_args()
  cases = token_mismatch = flips = 0
  worst = {"spam": 0.0, "nsfw": 0.0}
  with open(args.reference, encoding="utf-8") as left, open(args.rust, encoding="utf-8") as right:
    for a, b in zip(left, right, strict=True):
      a, b = json.loads(a), json.loads(b)
      cases += 1
      if a["ids"] != b["ids"]:
        token_mismatch += 1
      for question in worst:
        worst[question] = max(worst[question], abs(a[question] - b[question]))
        if (a[question] >= 0.5) != (b[question] >= 0.5):
          flips += 1
  result = {
    "cases": cases,
    "token_rows_differing": token_mismatch,
    "max_abs_dp": worst,
    "decision_flips_at_0_5": flips,
    "bound": args.bound,
  }
  result["pass"] = token_mismatch == 0 and max(worst.values()) < args.bound
  json.dump(result, sys.stdout)
  sys.stdout.write("\n")
  sys.exit(0 if result["pass"] else 1)


if __name__ == "__main__":
  main()
