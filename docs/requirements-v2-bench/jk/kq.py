# K (OpenSearch) runner: same queries.jsonl, same output shape as jtool run.
import json, sys, time, http.client, re

CJK = re.compile(r"[぀-ヿ㐀-鿿豈-﫿가-힯々ーｦ-ﾟ]")


def leaf(l):
  if "w" in l:
    w = l["w"]
    m = {"match": {"content": {"query": w, "operator": "and"}}}
    if CJK.search(w):
      return {
        "bool": {
          "should": [m, {"match_phrase": {"content.bigram": {"query": w, "boost": 0.25}}}],
          "minimum_should_match": 1,
        }
      }
    return m
  return {"match_phrase": {"content.bigram": l["p"]}}


def query(q, now):
  b = {"must": [leaf(l) for l in q.get("all", [])], "must_not": [leaf(l) for l in q.get("not", [])], "filter": []}
  if q.get("any"):
    b["must"].append({"bool": {"should": [leaf(l) for l in q["any"]], "minimum_should_match": 1}})
  if "kind" in q:
    b["filter"].append({"term": {"kind": q["kind"]}})
  if "author" in q:
    b["filter"].append({"term": {"pubkey": q["author"]}})
  b["must_not"].append({"range": {"expiration": {"lte": now}}})
  return {"bool": b}


def main():
  qfile, runs, limit, now = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
  c = http.client.HTTPConnection("127.0.0.1", 19200)

  def post(path, body):
    c.request("POST", path, json.dumps(body), {"content-type": "application/json"})
    return json.loads(c.getresponse().read())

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
