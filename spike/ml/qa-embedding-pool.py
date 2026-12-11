"""Embedding QA: stratified 20k subset of the 200k corpus, embeddings per model, top-10 pool for the 40 queries.

select  -> ids list (data dir only)
embed   -> vectors.npy for one model/precision (resumable, chunks of 2000)
pool    -> union of per-model top-10 per query; writes ids/ranks/cosines only (no text)
"""

import argparse
import hashlib
import json
import os
import re
import time
from pathlib import Path

import numpy as np
import yaml

from embed import DOCUMENT, QUERY, Encoder, dump, sha256
from sample import events

CJK = re.compile("[぀-ヿ㐀-鿿]")
QUOTA = {0: 3000, 1: 14500, 42: 1200, 1111: 1000, 30023: 10**9, 20: 10**9}


def bucket(e):
  n = len(e["content"])
  return (bool(CJK.search(e["content"])), 0 if n <= 40 else 1 if n <= 160 else 2)


def select(a):
  by = {}
  for e in events(a.corpus):
    if e["kind"] in QUOTA and e["content"].strip():
      by.setdefault((e["kind"], bucket(e)), []).append(
        (hashlib.sha256(b"argus-embedding-qa" + bytes.fromhex(e["id"])).digest(), e["id"])
      )
  kind_total = {}
  for (k, _), v in by.items():
    kind_total[k] = kind_total.get(k, 0) + len(v)
  chosen, report = [], {}
  for (k, b), v in sorted(by.items()):
    q = min(QUOTA[k], kind_total[k])
    n = max(1, round(q * len(v) / kind_total[k])) if v else 0
    pick = sorted(v)[:n]
    chosen += [i for _, i in pick]
    report[f"{k}/cjk={b[0]}/len={b[1]}"] = [len(v), len(pick)]
  chosen.sort()
  a.out.mkdir(parents=True, exist_ok=True)
  (a.out / "ids.txt").write_text("\n".join(chosen) + "\n")
  dump(a.out / "select-report.json", {"total": len(chosen), "strata": report})
  print(len(chosen))


def embed(a):
  if len(os.sched_getaffinity(0)) != a.threads:
    raise ValueError("affinity must match threads")
  ids = (a.work / "ids.txt").read_text().split()
  want = set(ids)
  text = {e["id"]: e["content"] for e in events(a.corpus) if e["id"] in want}
  enc = Encoder(a.model, a.tokenizer, a.threads, a.max_tokens)
  out = a.work / a.label
  out.mkdir(exist_ok=True)
  spent = 0.0
  for c in range(0, len(ids), 2000):
    part = out / f"v{c:06d}.npy"
    if part.exists():
      continue
    t = time.perf_counter()
    v = enc.encode([DOCUMENT + text[i] for i in ids[c : c + 2000]], 32)
    spent += time.perf_counter() - t
    np.save(part, v, allow_pickle=False)
    print(c + 2000, round(spent), "s", flush=True)
  qs = yaml.safe_load(a.queries.read_text())["queries"]
  np.save(out / "queries.npy", enc.encode([QUERY + r["q"] for r in qs], 1), allow_pickle=False)
  dump(
    out / "meta.json",
    {
      "model_sha256": sha256(a.model),
      "max_tokens": a.max_tokens,
      "threads": a.threads,
      "embed_s_this_invocation": spent,
      "docs": len(ids),
      "affinity": sorted(os.sched_getaffinity(0)),
    },
  )


def load(work, label):
  d = work / label
  v = np.concatenate([np.load(p) for p in sorted(d.glob("v*.npy"))])
  return v, np.load(d / "queries.npy")


def top(work, label, ids, k):
  v, q = load(work, label)
  s = q @ v.T
  res = []
  for row in s:
    order = sorted(np.argpartition(-row, k)[:k], key=lambda n: (-row[n], ids[n]))
    res.append([(ids[n], float(row[n])) for n in order])
  return res


def pool(a):
  ids = (a.work / "ids.txt").read_text().split()
  qs = yaml.safe_load(a.queries.read_text())["queries"]
  tops = {l: top(a.work, l, ids, 10) for l in a.labels}
  out = {
    "note": "ids, ranks and cosines only; bodies stay in the shared data dir. Judges must not be shown 'systems'.",
    "subset_ids_sha256": hashlib.sha256((a.work / "ids.txt").read_bytes()).hexdigest(),
    "systems": a.labels,
    "queries": {},
  }
  overlap = {}
  for qi, q in enumerate(qs):
    entry = {}
    for l in a.labels:
      for r, (i, c) in enumerate(tops[l][qi], 1):
        entry.setdefault(i, {"ranks": {}, "cos": {}})
        entry[i]["ranks"][l] = r
        entry[i]["cos"][l] = round(c, 4)
    out["queries"][q["id"]] = [{"id": i, **v} for i, v in sorted(entry.items())]
  for x in a.labels:
    for y in a.labels:
      if x < y:
        s = [len({i for i, _ in tops[x][n]} & {i for i, _ in tops[y][n]}) / 10 for n in range(len(qs))]
        overlap[f"{x}|{y}"] = {"mean_top10_overlap": float(np.mean(s)), "min": min(s)}
  out["top10_overlap"] = overlap
  out["pool_sizes"] = {q: len(v) for q, v in out["queries"].items()}
  dump(a.output, out)
  print(json.dumps(overlap))


p = argparse.ArgumentParser()
sub = p.add_subparsers(dest="cmd", required=True)
s = sub.add_parser("select")
s.add_argument("corpus", type=Path)
s.add_argument("out", type=Path)
s.set_defaults(f=select)
e = sub.add_parser("embed")
e.add_argument("corpus", type=Path)
e.add_argument("work", type=Path)
e.add_argument("label")
e.add_argument("model", type=Path)
e.add_argument("tokenizer", type=Path)
e.add_argument("queries", type=Path)
e.add_argument("--threads", type=int, required=True)
e.add_argument("--max-tokens", type=int, default=128)
e.set_defaults(f=embed)
q = sub.add_parser("pool")
q.add_argument("work", type=Path)
q.add_argument("queries", type=Path)
q.add_argument("output", type=Path)
q.add_argument("labels", nargs="+")
q.set_defaults(f=pool)
a = p.parse_args()
a.f(a)
