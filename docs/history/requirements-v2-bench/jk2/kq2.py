# K runner (round 3): routing designed from the requirements (see requirements-v2 §7.8).
# word/quote leaf -> must[ phrase on content.gram (CJK bigrams, latin words, emoji), phrase on content.sym (symbols) ]
#                    + should phrase on content (Sudachi words; scoring only, used by sort:relevance)
# zero_terms_query "all": a leaf with no symbols (or no letters) does not constrain that field.
import json, sys, time, http.client, os

PORT = int(os.environ.get("KPORT", "19201"))


def ph(field, text, boost=None):
  m = {"query": text, "zero_terms_query": "all"}
  if boost:
    m["boost"] = boost
  return {"match_phrase": {field: m}}


def leaf(l):
  t = l.get("w") or l.get("p")
  return {"bool": {"must": [ph("content.gram", t), ph("content.sym", t)], "should": [ph("content", t, 2.0)]}}


def query(q, now):
  b = {"must": [leaf(l) for l in q.get("all", [])], "must_not": [leaf(l) for l in q.get("not", [])], "filter": []}
  if q.get("any"):
    b["must"].append({"bool": {"should": [leaf(l) for l in q["any"]], "minimum_should_match": 1}})
  if "kind" in q:
    b["filter"].append({"term": {"kind": q["kind"]}})
  if "author" in q:
    b["filter"].append({"term": {"pubkey": q["author"]}})
  if "t" in q:
    b["filter"].append({"term": {"t": q["t"].lower()}})
  b["must_not"].append({"range": {"expiration": {"lte": now}}})
  return {"bool": b}


def main():
  cmd = sys.argv[1]
  c = http.client.HTTPConnection("127.0.0.1", PORT)

  def post(path, body):
    c.request("POST", path, json.dumps(body), {"content-type": "application/json"})
    return json.loads(c.getresponse().read())

  if cmd == "ids":  # ids <queries> <id> <now>: all matching ids (scroll by search_after on created_at)
    qfile, qid, now = sys.argv[2], sys.argv[3], int(sys.argv[4])
    for line in open(qfile):
      if not line.strip():
        continue
      q = json.loads(line)
      if q["id"] != qid:
        continue
      after = None
      while True:
        body = {
          "query": query(q, now),
          "size": 10000,
          "_source": False,
          "sort": [{"created_at": "desc"}, {"_id": "asc"}],
          "track_total_hits": False,
        }
        if after:
          body["search_after"] = after
        r = post("/ev/_search", body)
        hs = r["hits"]["hits"]
        for h in hs:
          print(h["_id"])
        if len(hs) < 10000:
          break
        after = hs[-1]["sort"]
    return
  qfile, runs, limit, now = sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), int(sys.argv[5])
  for line in open(qfile):
    if not line.strip():
      continue
    q = json.loads(line)
    for mode in ["new", "rel"]:
      body = {"query": query(q, now), "size": limit, "_source": False, "track_total_hits": False}
      if mode == "new":
        body["sort"] = [{"created_at": "desc"}]
      ts, took, top = [], [], []
      for i in range(runs + 1):
        st = time.perf_counter()
        r = post("/ev/_search?request_cache=false", body)
        e = (time.perf_counter() - st) * 1000
        if "error" in r:
          print(json.dumps({"id": q["id"], "error": r["error"]}), file=sys.stderr)
          break
        if i == 0:
          top = [h["_id"] for h in r["hits"]["hits"]]
        else:
          ts.append(e)
          took.append(r["took"])
      if not ts:
        continue
      ts.sort()
      took.sort()
      p = lambda a, r: a[round((len(a) - 1) * r)]
      count = post("/ev/_count", {"query": query(q, now)})["count"] if mode == "new" else 0
      print(
        json.dumps(
          {
            "sys": "K",
            "id": q["id"],
            "mode": mode,
            "limit": limit,
            "count": count,
            "p50": p(ts, 0.5),
            "p95": p(ts, 0.95),
            "max": ts[-1],
            "took_p95": p(took, 0.95),
            "top": top,
          }
        ),
        flush=True,
      )


main()
