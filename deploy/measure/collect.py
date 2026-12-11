#!/usr/bin/env python3
"""Emit measurement JSON with numeric metrics and fixed labels."""

import json
from collections import Counter
from pathlib import Path
import re
import sys


GAUGES = {
  "argus_index_bytes",
  "argus_snapshot_bytes",
  "argus_ingest_seq",
  "argus_ingest_safe_mode",
  "argus_ingest_spool_pending",
  "argus_ingest_spool_rejected_total",
  "argus_ingest_pre_rejected_total",
}
SERIES = re.compile(r"^([a-z_]+)(?:\{([^}]*)\})? (\d+)(?:\.0+)?$")
RESULT = re.compile(r'(?:^|,)result="([a-z_]+)"(?:,|$)')


def index_stats():
  gauges, outcomes = {}, {}
  documents = 0
  stats = Path("/state/ingest.prom")
  if not stats.exists():
    return {"available": False}
  for line in stats.read_text().splitlines():
    match = SERIES.fullmatch(line)
    if match is None:
      continue
    name, labels, raw = match.groups()
    value = int(raw)
    if name in GAUGES and labels is None:
      gauges[name.removeprefix("argus_")] = value
    if name == "argus_index_docs":
      documents += value
    if name == "argus_ingest_events_total" and labels is not None:
      result = RESULT.search(labels)
      if result:
        key = result.group(1)
        outcomes[key] = outcomes.get(key, 0) + value
  return {
    "available": True,
    "mtime_epoch": int(stats.stat().st_mtime),
    "documents": documents,
    "gauges": gauges,
    "process_event_outcomes": outcomes,
  }


def night(elapsed, complete, status, ingest_start):
  ledger = Path("/results/windows.tsv")
  rows = [tuple(map(int, line.split())) for line in ledger.read_text().splitlines()] if ledger.exists() else []
  return {
    "elapsed_seconds": int(elapsed),
    "complete": complete == "1",
    "exit_status": int(status),
    "ingest_start_epoch": int(ingest_start) if ingest_start else None,
    "all_nights_windows": len(rows),
    "all_nights_spool_written": sum(row[2] for row in rows),
    "all_nights_spool_rejected": sum(row[3] for row in rows),
    "all_nights_window_seconds": sum(row[4] for row in rows),
    "oldest_completed_unix_second": rows[-1][0] if rows else None,
    "index": index_stats(),
  }


def summary():
  records = [
    json.loads(path.read_text())
    for path in sorted(Path("/results").glob("night-*.json"), key=lambda path: path.stat().st_mtime_ns)
  ]
  processes = {}
  for record in records:
    start = record["ingest_start_epoch"]
    index = record["index"]
    if start is not None and index.get("mtime_epoch", 0) >= start:
      processes[start] = index["process_event_outcomes"]
  outcomes = Counter()
  for process in processes.values():
    outcomes.update(process)
  return {
    "night_runs": len(records),
    "elapsed_seconds": sum(record["elapsed_seconds"] for record in records),
    "latest_night": records[-1] if records else None,
    "measured_ingest_processes": len(processes),
    "ingest_event_outcomes": dict(outcomes),
  }


def resources():
  values = {}
  for line in sys.stdin:
    key, value = line.strip().split(" ", 1)
    if not re.fullmatch(r"[a-z][a-z0-9_]*", key) or not re.fullmatch(r"[0-9]+(?:\.[0-9]+)?|-", value):
      raise ValueError("non-numeric resource sample")
    values[key] = None if value == "-" else float(value) if "." in value else int(value)
  return {"index": index_stats(), "resources": values}


match sys.argv[1:]:
  case ["documents"]:
    result = index_stats()["documents"]
  case ["index"]:
    result = index_stats()
  case ["night", elapsed, complete, status, ingest_start]:
    result = night(elapsed, complete, status, ingest_start)
  case ["summary"]:
    result = summary()
  case ["resources"]:
    result = resources()
  case _:
    raise SystemExit(
      "usage: collect.py index | documents | night ELAPSED DONE STATUS INGEST_START | summary | resources"
    )
print(json.dumps(result, indent=2, sort_keys=True))
