import json, sys, subprocess, http.client, random, importlib.util

spec = importlib.util.spec_from_file_location("kq", "kq_lib.py")
qid = sys.argv[1]
now = int(sys.argv[3])  # the `now` the bench used (the copy time)
q = next(json.loads(l) for l in open("queries2.jsonl") if json.loads(l)["id"] == qid)
J = set(
  subprocess.run(
    ["jtool/target/release/jtool", "ids", sys.argv[2], "queries2.jsonl", qid, str(now)], capture_output=True, text=True
  ).stdout.split()
)
import kq_lib

c = http.client.HTTPConnection("127.0.0.1", 19200)


def post(path, body):
  c.request("POST", path, json.dumps(body), {"content-type": "application/json"})
  return json.loads(c.getresponse().read())


K = set()
r = post("/ev/_search?scroll=1m", {"query": kq_lib.query(q, now), "size": 5000, "_source": False})
while r["hits"]["hits"]:
  K |= {h["_id"] for h in r["hits"]["hits"]}
  r = post("/_search/scroll", {"scroll": "1m", "scroll_id": r["_scroll_id"]})
print(f"{qid}: J={len(J)} K={len(K)} both={len(J & K)} Jonly={len(J - K)} Konly={len(K - J)}")
random.seed(1)
for name, s in [("J-only", J - K), ("K-only", K - J)]:
  for i in random.sample(sorted(s), min(10, len(s))):
    c.request("GET", f"/ev/_doc/{i}")
    d = json.loads(c.getresponse().read())
    t = d["_source"]["content"].replace("\n", " ")
    print(f"  {name}: {t[:110]}")
