"""Render the report's timing and scale tables from the committed JSON."""

from collections import defaultdict
import json
from math import ceil, log
from pathlib import Path
import re
from statistics import mean


ROOT = Path(__file__).resolve().parents[2]
ML = ROOT / "spike/ml/results"
ANN = ROOT / "spike/vectors/results"
TOTAL = 9_500_000
POSTS = 7_654_651
PROFILES = 1_860_000
KIND_1 = 7_459_000


def read(path):
  return json.loads(path.read_text())


def bounds(series, digits=2):
  values = list(series)
  low, high = min(values), max(values)
  if len(values) == 1:
    return f"{low:.{digits}f} (1回)"
  return f"{low:.{digits}f}–{high:.{digits}f}"


def table(header, rows):
  print("| " + " | ".join(header.split(";")) + " |")
  print("|" + "---|" * len(header.split(";")))
  for row in rows:
    print("| " + " | ".join(map(str, row)) + " |")
  print()


def ml_tables():
  groups = defaultdict(list)
  for path in sorted(ML.glob("*.json")):
    match = re.fullmatch(r"(\d+)m-(fp32|int8(?:-reduced)?)-t(4|8|16)(?:-cap(\d+))?-r[12]", path.stem)
    if match:
      size, precision, threads, cap = match.groups()
      groups[int(size), precision, int(threads), int(cap or 128)].append(read(path))
  models, d6, nightly = [], [], []
  stats = read(ML / "corpus-stats.json")
  month = stats["posts_per_day"]["mean"] * stats["mean_days_per_month"]
  for (size, precision, threads, cap), rows in sorted(groups.items()):
    speed = mean(row["documents_per_s"] for row in rows)
    throughput = bounds(row["documents_per_s"] for row in rows)
    p50 = bounds(row["query_latency_ms"]["p50"] for row in rows)
    p95 = bounds(row["query_latency_ms"]["p95"] for row in rows)
    if cap == 128 and threads != 8:
      models.append(
        (
          f"{size}m",
          precision,
          rows[0]["dimensions"],
          f"{rows[0]['model_bytes'] / 2**20:.1f}",
          threads,
          throughput,
          p50,
          p95,
          bounds((row["peak_rss_mib"] for row in rows), 1),
        )
      )
    if cap == 128 and threads == 4:
      hours = TOTAL / speed / 3600
      latency = max(row["query_latency_ms"]["p95"] for row in rows) <= 50
      d6.append(
        (
          f"{size}m",
          precision,
          f"{hours:,.1f}",
          ceil(hours / 6),
          "内" if latency else "超",
          "達成" if hours <= 30 and latency else "未達",
        )
      )
    if size == 310 and threads in (4, 8):
      nights = [ceil(n / speed / 21600) for n in (POSTS, PROFILES, month * 3, month * 6, month * 12, KIND_1)]
      nightly.append((precision, threads, cap, throughput, p95, *nights))
  print("### モデル別 CPU の実測\n")
  table("モデル;精度;次元;ONNX MiB;コア;件/秒;問い p50 ms;問い p95 ms;ピーク RSS MiB", models)
  table("モデル;精度;950 万件 時間;6 時間枠;4 コア p95 50 ms;D6 ローカル目安", d6)
  print("### 310m の夜間所要晩数\n")
  table("精度;コア;上限;件/秒;問い p95 ms;全投稿;プロフィール;3か月;6か月;12か月;kind 1 全件", nightly)


def ann_tables():
  groups = defaultdict(list)
  for path in sorted(ANN.glob("*-search.json")):
    match = re.fullmatch(r"(.+)-(\d+)-(i8|f16|ivfpq)-r[12]-search", path.stem)
    if match:
      label, dim, method = match.groups()
      groups[label, int(dim), method].append((read(path.with_name(path.name.replace("-search", "-build"))), read(path)))
  capacity, searches, filters = [], [], []
  for (label, dim, method), runs in sorted(groups.items()):
    count = runs[0][0]["rows"]
    if count != 200_000:
      continue
    scale = TOTAL / count
    size = mean(b["bytes"] for b, _ in runs)
    build_s = mean(b["build_s"] for b, _ in runs)
    if method == "ivfpq":
      train_s = mean(b["training_s"] for b, _ in runs)
      estimated_s = 20 * train_s + scale * (build_s - train_s)
      estimated_bytes = TOTAL * 40 + 20 * max(0, size - count * 40)
      latency_scale = 500_000 / count
    else:
      latency_scale = log(500_000) / log(count)
      estimated_s = scale * latency_scale * build_s
      estimated_bytes = scale * size
    warm = [s["rss_after_warmup_mib"] - s["rss_before_mib"] for _, s in runs]
    warm_capacity = estimated_bytes / 2**20 + 20 * max(0, mean(warm) - size / 2**20)
    capacity.append(
      (
        label,
        dim,
        method,
        f"{size / 2**20:.1f}",
        bounds((b["build_s"] for b, _ in runs), 1),
        bounds((b["build_peak_rss_mib"] for b, _ in runs), 1),
        bounds(warm, 1),
        f"{estimated_bytes / 2**30:.2f}",
        f"{warm_capacity / 1024:.2f}",
        f"{estimated_s / 3600:.2f}",
      )
    )
    for workers in (1, 4):
      k10, k100 = ([s["unfiltered"][str(workers)][str(k)] for _, s in runs] for k in (10, 100))
      times = ["/".join(bounds((r[f"p{p}_ms"] for r in query), 3) for p in (50, 95)) for query in (k10, k100)]
      p95 = ceil(16 / workers) * latency_scale * max(r["p95_ms"] for r in k100)
      searches.append(
        (
          label,
          dim,
          method,
          workers,
          *times,
          bounds((r["recall"] for r in k10), 3),
          bounds((r["recall"] for r in k100), 3),
          f"{p95:.2f}",
        )
      )
    for kind in ("postfilter", "ivf_selector", "exact"):
      metrics = [s["filtered"][kind] for _, s in runs if kind in s["filtered"]]
      if not metrics:
        continue
      recall = bounds((r["recall"] for r in metrics), 3) if kind != "exact" else "—"
      short = bounds((r["short"] for r in metrics), 0) if kind != "exact" else "—"
      filters.append((label, dim, method, kind, bounds((r["p95_ms"] for r in metrics), 3), recall, short))
  print("### ANN の実測と 950 万件への外挿\n")
  table("入力;次元;方式;20万 MiB;構築秒;構築 RSS MiB;mmap RSS 増分 MiB;950万 GiB;950万 常駐 GiB;950万 構築 h", capacity)
  table("入力;次元;方式;ワーカー;@10 p50/p95 ms;@100 p50/p95 ms;recall@10;recall@100;950万 @100 p95 ms", searches)
  table("入力;次元;方式;C17; p95 ms;recall@100;100 件未満 / 120 試行", filters)


def parity_table():
  rows = []
  for size in (30, 70, 130, 310):
    path = ML / f"{size}m-parity.json"
    if not path.exists():
      continue
    for name, m in read(path).items():
      if name == "reference":
        continue
      aligned = m.get("same_tokens_cosine")
      rows.append(
        (
          f"{size}m",
          name,
          f"{m['minimum']:.9f}",
          f"{m['mean']:.9f}",
          f"{m['below_threshold']}/{m['count']}",
          m["tokens_equal_rows"],
          f"{aligned['minimum']:.12f}" if aligned else "—",
        )
      )
  print("### CPU 出力の一致\n")
  table("モデル;比較先;cos 最小;cos 平均;0.999 未満;トークン列一致 行数;同じ列の最小 cos", rows)


if __name__ == "__main__":
  ml_tables()
  parity_table()
  ann_tables()
