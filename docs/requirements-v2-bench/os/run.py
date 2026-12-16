# Speed runner (requirements-v2 §7.9 conditions: warm, 1 discarded + N measured runs, limit 20).
#   run.py raw <bodies.jsonl> <os_url> <runs> <label>     exact argus-os bodies to /argus-events/_search
#   run.py e2e <bodies.jsonl> <serve_url> <runs> <label>  POST /api/search {q, limit, sort} (recheck included)
#   run.py conc <bodies.jsonl> <serve_url> <clients> <seconds> <label>   parallel HTTP clients over the mix
#   run.py ids <bodies.jsonl> <os_url> <outdir> <id>...   every matching id (newest mode) to <outdir>/<id>.os
# bodies.jsonl comes from `ostool bodies`. Prints TSV rows (no ids, no text). Counts are `_count` (newest).
import json, sys, time, http.client, threading, urllib.parse


def conn(url):
  u = urllib.parse.urlparse(url)
  return http.client.HTTPConnection(u.hostname, u.port, timeout=30)


def post(c, path, body):
  c.request("POST", path, json.dumps(body), {"content-type": "application/json"})
  r = c.getresponse()
  return r.status, r.read()


def pct(a, r):
  return a[round((len(a) - 1) * r)]


def lines(path):
  return [json.loads(line) for line in open(path) if line.strip()]


def raw(path, url, runs, label):
  c = conn(url)
  print("label\tpath\tid\tmode\tlimit\tcount\thits\tp50_ms\tp95_ms\tmax_ms\ttook_p95_ms\terrors", flush=True)
  for b in lines(path):
    ts, took, errors, hits = [], [], 0, 0
    for i in range(runs + 1):
      st = time.perf_counter()
      s, data = post(c, "/argus-events/_search?allow_partial_search_results=false", b["body"])
      e = (time.perf_counter() - st) * 1000
      r = json.loads(data)
      if s != 200 or r.get("timed_out") or r.get("_shards", {}).get("failed"):
        errors += 1
        continue
      if i == 0:
        hits = len(r["hits"]["hits"])
        continue
      ts.append(e)
      took.append(r["took"])
    count = ""
    if b["mode"] == "new":
      s, data = post(c, "/argus-events/_count", b["count_body"])
      count = json.loads(data).get("count", "err")
    ts.sort()
    took.sort()
    row = [label, "raw", b["id"], b["mode"], 20, count, hits]
    row += (
      [round(pct(ts, 0.5), 1), round(pct(ts, 0.95), 1), round(ts[-1], 1), pct(took, 0.95)] if ts else ["", "", "", ""]
    )
    print("\t".join(map(str, row + [errors])), flush=True)


def search_body(b):
  return {"q": b["q"], "limit": 20, "sort": "newest" if b["mode"] == "new" else "relevance"}


def e2e(path, url, runs, label):
  c = conn(url)
  print("label\tpath\tid\tmode\tlimit\tcount\thits\tp50_ms\tp95_ms\tmax_ms\ttook_p95_ms\terrors", flush=True)
  for b in lines(path):
    ts, errors, hits, codes = [], 0, 0, set()
    for i in range(runs + 1):
      st = time.perf_counter()
      s, data = post(c, "/api/search", search_body(b))
      e = (time.perf_counter() - st) * 1000
      if s != 200:
        errors += 1
        codes.add(s)
        continue
      if i == 0:
        hits = len(json.loads(data)["hits"])
        continue
      ts.append(e)
    ts.sort()
    row = [label, "e2e", b["id"], b["mode"], 20, "", hits]
    row += [round(pct(ts, 0.5), 1), round(pct(ts, 0.95), 1), round(ts[-1], 1), ""] if ts else ["", "", "", ""]
    err = errors if not codes else f"{errors}:{','.join(map(str, sorted(codes)))}"
    print("\t".join(map(str, row + [err])), flush=True)


def conc(path, url, clients, seconds, label):
  bodies = lines(path)
  lat, errs, codes, lock = [], [0], {}, threading.Lock()
  end = time.perf_counter() + seconds

  def worker(k):
    c = conn(url)
    i = k
    while time.perf_counter() < end:
      b = bodies[i % len(bodies)]
      i += clients
      st = time.perf_counter()
      try:
        s, _ = post(c, "/api/search", search_body(b))
      except Exception:
        s = -1
        c = conn(url)
      e = (time.perf_counter() - st) * 1000
      with lock:
        if s == 200:
          lat.append(e)
        else:
          errs[0] += 1
          codes[s] = codes.get(s, 0) + 1

  th = [threading.Thread(target=worker, args=(k,)) for k in range(clients)]
  for t in th:
    t.start()
  for t in th:
    t.join()
  lat.sort()
  print("label\tclients\tseconds\trequests\trps\tp50_ms\tp95_ms\tp99_ms\tmax_ms\terrors\tcodes")
  print(
    "\t".join(
      map(
        str,
        [
          label,
          clients,
          seconds,
          len(lat) + errs[0],
          round(len(lat) / seconds, 1),
          round(pct(lat, 0.5), 1),
          round(pct(lat, 0.95), 1),
          round(pct(lat, 0.99), 1),
          round(lat[-1], 1),
          errs[0],
          json.dumps(codes),
        ],
      )
    ),
    flush=True,
  )


def ids(path, url, outdir, wanted):
  c = conn(url)
  for b in lines(path):
    if b["mode"] != "new" or b["id"] not in wanted:
      continue
    body = dict(b["body"], size=10000)
    with open(f"{outdir}/{b['id']}.os", "w") as f:
      while True:
        s, data = post(c, "/argus-events/_search", body)
        hs = json.loads(data)["hits"]["hits"]
        for h in hs:
          f.write(h["_id"] + "\n")
        if len(hs) < 10000:
          break
        body["search_after"] = hs[-1]["sort"]


cmd = sys.argv[1]
if cmd == "raw":
  raw(sys.argv[2], sys.argv[3], int(sys.argv[4]), sys.argv[5])
elif cmd == "e2e":
  e2e(sys.argv[2], sys.argv[3], int(sys.argv[4]), sys.argv[5])
elif cmd == "ids":
  ids(sys.argv[2], sys.argv[3], sys.argv[4], set(sys.argv[5:]))
elif cmd == "conc":
  conc(sys.argv[2], sys.argv[3], int(sys.argv[4]), float(sys.argv[5]), sys.argv[6])
