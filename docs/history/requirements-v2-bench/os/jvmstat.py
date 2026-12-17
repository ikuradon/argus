# Print JVM heap/GC and index segment/store stats of the single node as "<label>\t<key>\t<value>".
#   curl -s "$os/_nodes/stats/jvm,indices" | jvmstat.py <label>
import json, sys

label = sys.argv[1]
n = list(json.load(sys.stdin)["nodes"].values())[0]
m, g, i = n["jvm"]["mem"], n["jvm"]["gc"]["collectors"], n["indices"]
rows = [("heap_used_mib", m["heap_used_in_bytes"] // 2**20), ("heap_max_mib", m["heap_max_in_bytes"] // 2**20)]
for k in ("young", "old"):
  rows += [(f"gc_{k}_count", g[k]["collection_count"]), (f"gc_{k}_ms", g[k]["collection_time_in_millis"])]
rows += [("segments", i["segments"]["count"]), ("store_mib", i["store"]["size_in_bytes"] // 2**20)]
for k, v in rows:
  print(f"{label}\t{k}\t{v}")
