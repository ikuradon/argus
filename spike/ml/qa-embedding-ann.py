"""Embedding QA: recall of USearch HNSW (f16/i8) and Faiss IVF-PQ (with/without exact rescoring) on real ruri vectors (20k rows)."""

import json, sys
from pathlib import Path
import faiss, numpy as np
from usearch.index import Index

work, label, out = Path(sys.argv[1]), sys.argv[2], Path(sys.argv[3])
d = work / label
v = np.concatenate([np.load(p) for p in sorted(d.glob("v*.npy"))]).astype(np.float32)
q40 = np.load(d / "queries.npy").astype(np.float32)
rng = np.random.default_rng(7)
self_rows = rng.choice(len(v), 500, replace=False)  # "similar posts" use: doc as query, self excluded
sets = {"q40": (q40, None), "doc500": (v[self_rows], self_rows)}
n, dim = v.shape
faiss.omp_set_num_threads(1)


def truth(qs, excl, k=100):
  s = qs @ v.T
  if excl is not None:
    s[np.arange(len(qs)), excl] = -np.inf
  return np.argsort(-s, axis=1)[:, :k], s


def recall(found, t, k):
  return float(np.mean([len(set(f[:k].tolist()) & set(r[:k].tolist())) / k for f, r in zip(found, t)]))


res = {"rows": n, "dim": dim}
hn = {}
for dt in ("f16", "i8"):
  ix = Index(ndim=dim, metric="cos", dtype=dt, connectivity=16, expansion_add=128, expansion_search=128)
  ix.add(np.arange(n, dtype=np.uint64), v, threads=1)
  hn[dt] = ix
nlist, pm = 128, dim // 8
ivf = faiss.IndexIVFPQ(faiss.IndexFlatL2(dim), dim, nlist, pm, 8)
ivf.cp.seed = ivf.pq.cp.seed = 123
ivf.train(v)
ivf.add(v)
for name, (qs, excl) in sets.items():
  t, s = truth(qs, excl)
  r = {}
  for dt, ix in hn.items():
    f = [ix.search(x, count=101).keys.astype(np.int64) for x in qs]
    if excl is not None:
      f = [np.array([i for i in row if i != e][:100]) for row, e in zip(f, excl)]
    r[f"hnsw-{dt}"] = {"r10": recall(f, t, 10), "r100": recall(f, t, 100)}
  for npb in (4, 8, 16, 32):
    p = faiss.SearchParametersIVF(nprobe=npb)
    _, I = ivf.search(qs, 401, params=p)
    base = []
    resc = []
    for i, row in enumerate(I):
      row = [x for x in row if x >= 0 and (excl is None or x != excl[i])]
      base.append(np.array(row[:100]))
      c = np.array(row[:400])
      resc.append(c[np.argsort(-(v[c] @ qs[i]))][:100] if len(c) else c)
    r[f"ivfpq-nlist{nlist}-nprobe{npb}"] = {"r10": recall(base, t, 10), "r100": recall(base, t, 100)}
    r[f"ivfpq-nlist{nlist}-nprobe{npb}+rescore400"] = {"r10": recall(resc, t, 10), "r100": recall(resc, t, 100)}
  res[name] = r
out.write_text(json.dumps(res, indent=1) + "\n")
for k in ("q40", "doc500"):
  print(k)
  for m, x in res[k].items():
    print(f"  {m:40s} r10 {x['r10']:.3f} r100 {x['r100']:.3f}")
