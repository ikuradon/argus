# Host / process / container sampler for the OpenSearch bench (TSV on stdout).
# mon.py <interval_s> [--pid PID] [--cgroup DIR] [--os URL] [--metrics URL]
# Columns: t, load1, host_busy_pct, host_iowait_pct, pid_cpu_pct, pid_rss_mb, cg_cpu_pct, cg_mem_mb,
# cg_anon_mb, cg_file_mb, heap_used_mb, gc_young, gc_old, extra (one metric line value from --metrics).
import argparse, json, os, sys, time, urllib.request

ap = argparse.ArgumentParser()
ap.add_argument("interval", type=float)
ap.add_argument("--pid", type=int)
ap.add_argument("--cgroup")
ap.add_argument("--os")
ap.add_argument("--metrics", help="URL of a Prometheus endpoint")
ap.add_argument("--metric", default="argus_mirror_indexed_total")
a = ap.parse_args()
TICK = os.sysconf("SC_CLK_TCK")
PAGE = os.sysconf("SC_PAGE_SIZE")


def host():
  f = open("/proc/stat").readline().split()[1:]
  v = list(map(int, f))
  return sum(v), v[3] + v[4], v[4]


def proc():
  if not a.pid:
    return None
  try:
    s = open(f"/proc/{a.pid}/stat").read().rsplit(")", 1)[1].split()
    rss = int(open(f"/proc/{a.pid}/statm").read().split()[1]) * PAGE
    return int(s[11]) + int(s[12]), rss
  except FileNotFoundError:
    return None


def cg():
  if not a.cgroup:
    return None
  try:
    use = [int(line.split()[1]) for line in open(a.cgroup + "/cpu.stat") if line.startswith("usage_usec")][0]
    mem = int(open(a.cgroup + "/memory.current").read())
    st = dict(line.split() for line in open(a.cgroup + "/memory.stat"))
    return use, mem, int(st["anon"]), int(st["file"])
  except (FileNotFoundError, OSError):
    return None


def get(url):
  try:
    return urllib.request.urlopen(url, timeout=2).read().decode()
  except Exception:
    return None


def jvm():
  if not a.os:
    return ("-", "-", "-")
  r = get(a.os + "/_nodes/stats/jvm?filter_path=nodes.*.jvm.mem.heap_used_in_bytes,nodes.*.jvm.gc")
  if not r:
    return ("-", "-", "-")
  n = list(json.loads(r)["nodes"].values())[0]["jvm"]
  c = n["gc"]["collectors"]
  return (round(n["mem"]["heap_used_in_bytes"] / 2**20), c["young"]["collection_count"], c["old"]["collection_count"])


def metric():
  if not a.metrics:
    return "-"
  r = get(a.metrics)
  if not r:
    return "-"
  for line in r.splitlines():
    if line.startswith(a.metric + " ") or line.startswith(a.metric + "{"):
      return line.rsplit(" ", 1)[1]
  return "-"


print(
  "t\tload1\thost_busy_pct\thost_iowait_pct\tpid_cpu_pct\tpid_rss_mb\tcg_cpu_pct\tcg_mem_mb\tcg_anon_mb\tcg_file_mb\theap_used_mb\tgc_young\tgc_old\t"
  + a.metric,
  flush=True,
)
ph, pp, pc, pt = host(), proc(), cg(), time.time()
while True:
  time.sleep(a.interval)
  h, p, c, t = host(), proc(), cg(), time.time()
  dt = t - pt
  tot = h[0] - ph[0] or 1
  busy = 100 * (1 - (h[1] - ph[1]) / tot)
  iow = 100 * (h[2] - ph[2]) / tot
  pcpu = prss = "-"
  if p and pp:
    pcpu = round(100 * (p[0] - pp[0]) / TICK / dt, 1)
    prss = round(p[1] / 2**20)
  ccpu = cmem = canon = cfile = "-"
  if c and pc:
    ccpu = round(100 * (c[0] - pc[0]) / 1e6 / dt, 1)
    cmem, canon, cfile = (round(x / 2**20) for x in c[1:])
  load1 = open("/proc/loadavg").read().split()[0]
  hu, gy, go = jvm()
  row = [round(t, 1), load1, round(busy, 1), round(iow, 1), pcpu, prss, ccpu, cmem, canon, cfile, hu, gy, go, metric()]
  print("\t".join(map(str, row)), flush=True)
  ph, pp, pc, pt = h, p, c, t
  if a.pid and not p:
    break
