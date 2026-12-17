# Spec vectors for K (§7.8): load into index "spec" built from os/index.json, then check the kq2 routing.
import json, http.client, os, sys

here = os.path.dirname(os.path.abspath(__file__))
sys.argv = ["x", "x"]
exec(open(os.path.join(here, "kq2.py")).read().replace("main()\n", ""))
docs = {
  "d1": "頑張って！⚡",
  "d2": "⚡️",
  "d3": "🐙🍣🍡",
  "d4": "おはのすです( `･ω･)ﾉﾞ",
  "d5": "https://share.yabu.me/abc",
  "d6": "NIP-50 対応",
  "d7": "nip05 の設定と 50 円",
  "d8": "#Nostr始めました",
  "d9": "ｻｰﾊﾞｰ落ちた",
  "d10": "ずんだもん",
  "d11": "あざぶじゅばん",
  "d12": "東京都に住む",
  "d13": "(´・ω・`)ｼｮﾎﾞｰﾝ",
  "d14": "京都に行く",
}
# 京都 also matches 東京都: Japanese is a 2-gram phrase (M8), the same as J.
cases = [
  ("⚡", {"d1", "d2"}),
  ("🍣", {"d3"}),
  ("(´・ω・`)", {"d13"}),
  ("yabu.me", {"d5"}),
  ("NIP-50", {"d6"}),
  ("nostr", {"d8"}),
  ("サーバー", {"d9"}),
  ("さーばー", {"d9"}),
  ("ズンダモン", {"d10"}),
  ("ざぶとん", set()),
  ("東京", {"d12"}),
  ("京都", {"d12", "d14"}),
]
c = http.client.HTTPConnection("127.0.0.1", PORT)


def req(m, p, b):
  c.request(m, p, b.encode(), {"content-type": "application/x-ndjson" if p.endswith("_bulk") else "application/json"})
  return json.loads(c.getresponse().read())


req("DELETE", "/spec", "")
req("PUT", "/spec", open(os.path.join(here, "..", "os", "index.json")).read())
req(
  "POST",
  "/spec/_bulk?refresh=true",
  "".join(
    json.dumps({"index": {"_id": k}}) + "\n" + json.dumps({"content": v, "kind": 1, "created_at": 1}) + "\n"
    for k, v in docs.items()
  ),
)
bad = 0
for t, exp in cases:
  got = {
    h["_id"]
    for h in req(
      "POST", "/spec/_search", json.dumps({"query": query({"all": [{"w": t}]}, 10**10), "size": 50, "_source": False})
    )["hits"]["hits"]
  }
  bad += got != exp
  print("OK " if got == exp else "NG ", t, sorted(got), "expected", sorted(exp))
req("DELETE", "/spec", "")
sys.exit(1 if bad else 0)
