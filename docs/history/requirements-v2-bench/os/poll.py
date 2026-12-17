# Timeline poller: mirror state generation (OpenSearch) and serve's live publication sample.
#   poll.py <os_url> <serve_metrics_url|-> <seconds> [interval_s]
# TSV on stdout: t, kind (state|live), generation/batch, value columns. Only on change.
import json, sys, time, urllib.request

OS, METRICS, SECONDS = sys.argv[1], sys.argv[2], float(sys.argv[3])
STEP = float(sys.argv[4]) if len(sys.argv) > 4 else 0.05


def get(url):
  try:
    return urllib.request.urlopen(url, timeout=2).read().decode()
  except Exception:
    return None


print("t\tkind\tbatch\tmax_seq_or_seconds\tsamples\tstate\ttargets", flush=True)
last_state = last_live = None
end = time.time() + SECONDS
while time.time() < end:
  t = time.time()
  r = get(OS + "/argus-mirror-state/_doc/state")
  if r:
    s = json.loads(r).get("_source")
    if s and s["generation"] != last_state:
      last_state = s["generation"]
      print(f"{t:.3f}\tstate\t{s['generation']}\t{s['max_seq']}\t\t\t", flush=True)
  if METRICS != "-":
    m = get(METRICS)
    if m:
      v = {}
      for line in m.splitlines():
        if line.startswith("argus_serve_live_publication_"):
          k, val = line.split(" ", 1)
          v[k[len("argus_serve_live_publication_") :]] = val
      key = (v.get("batch"), v.get("samples"), v.get("state"))
      if key != last_live:
        last_live = key
        print(
          f"{t:.3f}\tlive\t{v.get('batch')}\t{v.get('seconds')}\t{v.get('samples')}\t{v.get('state')}\t{v.get('targets')}",
          flush=True,
        )
  time.sleep(max(0, STEP - (time.time() - t)))
