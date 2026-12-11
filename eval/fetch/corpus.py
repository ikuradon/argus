"""Collect or re-fetch the public S0a corpus under the relay request budget."""

import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import re
import sys
import time

from coincurve import PublicKeyXOnly
from websockets.exceptions import WebSocketException
from websockets.sync.client import connect
import zstandard


RELAY = "wss://yabu.me"
KINDS = (0, 1, 42, 30023, 1111, 20)
LIMIT = 500
REPLAY_BATCH = 100
INTERVAL = 0.5
TIME_LIMIT = 1800
TARGET = 200_000
HEX32 = re.compile(r"[0-9a-f]{64}")
HEX64 = re.compile(r"[0-9a-f]{128}")


class RelayError(Exception):
  pass


def encode(value):
  return json.dumps(value, separators=(",", ":"), ensure_ascii=False).encode()


def verified(event):
  try:
    event_id, key, timestamp, kind, tags, content, sig = (
      event[name] for name in ("id", "pubkey", "created_at", "kind", "tags", "content", "sig")
    )
    if (
      not HEX32.fullmatch(event_id)
      or not HEX32.fullmatch(key)
      or not HEX64.fullmatch(sig)
      or type(timestamp) is not int
      or timestamp < 0
      or type(kind) is not int
      or not isinstance(tags, list)
      or any(not isinstance(tag, list) or any(not isinstance(v, str) for v in tag) for tag in tags)
      or not isinstance(content, str)
    ):
      return None
    digest = hashlib.sha256(encode([0, key, timestamp, kind, tags, content])).digest()
    if digest.hex() == event_id and PublicKeyXOnly(bytes.fromhex(key)).verify(bytes.fromhex(sig), digest):
      return dict(id=event_id, pubkey=key, created_at=timestamp, kind=kind, tags=tags, content=content, sig=sig)
  except (KeyError, TypeError, ValueError, UnicodeError):
    pass
  return None


class Relay:
  def __init__(self, deadline):
    self.deadline = deadline
    self.connection = None
    self.last_request = float("-inf")
    self.requests = 0
    self.errors = Counter()

  def close(self):
    if self.connection is not None:
      self.connection.close()
      self.connection = None

  def page(self, filters):
    for _ in range(3):
      try:
        if self.connection is None:
          self.connection = connect(
            RELAY,
            open_timeout=min(10, self.remaining()),
            close_timeout=1,
            max_size=4 * 1024 * 1024,
            proxy=None,
          )
        delay = self.last_request + INTERVAL - time.monotonic()
        if delay > 0:
          time.sleep(min(delay, self.remaining()))
        timeout = min(20, self.remaining())
        self.requests += 1
        self.connection.send(
          json.dumps(
            [
              "REQ",
              "argus-s0a",
              {
                "limit": LIMIT,
                "kinds": KINDS,
                **filters,
              },
            ]
          )
        )
        self.last_request = time.monotonic()
        events = []
        page_deadline = time.monotonic() + timeout
        while True:
          wait = min(page_deadline - time.monotonic(), self.remaining())
          if wait <= 0:
            raise TimeoutError()
          message = json.loads(self.connection.recv(timeout=wait))
          if not isinstance(message, list) or len(message) < 2 or message[1] != "argus-s0a":
            continue
          if message[0] == "EVENT" and len(message) == 3:
            events.append(message[2])
            if len(events) > LIMIT:
              raise RelayError("over_limit")
          elif message[0] == "CLOSED":
            raise RelayError("CLOSED")
          elif message[0] == "EOSE":
            return events
      except (TimeoutError, OSError, ValueError, WebSocketException, RelayError) as exc:
        self.errors[str(exc) if isinstance(exc, RelayError) else type(exc).__name__] += 1
        self.close()
        if time.monotonic() >= self.deadline:
          raise TimeoutError() from None
        time.sleep(min(1, self.remaining()))
    raise RelayError("three_consecutive_request_failures")

  def remaining(self):
    seconds = self.deadline - time.monotonic()
    if seconds <= 0:
      raise TimeoutError()
    return seconds


def collect(args, deny, relay, writer, digest, counts, stats, ordered_ids):
  initial_until = args.until if args.until is not None else int(time.time())
  replay = args.replay.read_text().splitlines() if args.replay else None
  if replay is not None and (len(replay) != len(set(replay)) or not all(map(HEX32.fullmatch, replay))):
    raise RelayError("invalid_replay_ids")
  until = initial_until
  seen = set()
  earliest = latest = None
  stop = "target"
  while len(ordered_ids) < (len(replay) if replay is not None else TARGET):
    try:
      batch = replay[len(ordered_ids) : len(ordered_ids) + REPLAY_BATCH] if replay is not None else None
      page = relay.page({"ids": batch} if batch is not None else {"until": until})
    except TimeoutError:
      stop = "time_limit"
      break
    if not page and batch is None:
      stop = "exhausted"
      break
    events = {}
    timestamps = []
    for raw in page:
      # Pagination is based on the relay's slots, including excluded or invalid events.
      timestamp = raw.get("created_at") if isinstance(raw, dict) else None
      if batch is None and type(timestamp) is int and 0 <= timestamp <= until:
        timestamps.append(timestamp)
      event = verified(raw)
      if event is None:
        stats["invalid"] += 1
        continue
      event_id = event["id"]
      if event["kind"] not in KINDS or (batch is None and event["created_at"] > until):
        stats["outside_filter"] += 1
        continue
      if event_id in seen or event_id in events:
        stats["duplicate"] += 1
        continue
      if event["pubkey"] in deny:
        stats["denied"] += 1
        continue
      events[event_id] = event
    if batch is not None:
      if any(event_id not in events for event_id in batch):
        raise RelayError("replay_event_missing_or_filtered")
      order = batch
    else:
      order = sorted(events, key=lambda event_id: (-events[event_id]["created_at"], event_id))
    for event_id in order:
      event = events[event_id]
      timestamp = event["created_at"]
      earliest = timestamp if earliest is None else min(earliest, timestamp)
      latest = timestamp if latest is None else max(latest, timestamp)
      line = encode(event) + b"\n"
      writer.write(line)
      digest.update(line)
      stats["json_bytes"] += len(line) - 1
      body = event["content"]
      stats["content_bytes"] += len(body.encode())
      stats["cjk"] += bool(re.search(r"[\u3040-\u30ff\u3400-\u9fff\uf900-\ufaff\U00020000-\U000323af]", body))
      counts[event["kind"]] += 1
      seen.add(event_id)
      ordered_ids.append(event_id)
      if batch is None and len(ordered_ids) == TARGET:
        break
    if batch is None and len(ordered_ids) < TARGET:
      if len(timestamps) != len(page):
        raise RelayError("invalid_pagination_timestamp")
      boundary = min(timestamps)
      if boundary == until:
        if len(page) == LIMIT:
          raise RelayError("saturated_timestamp")
        # A short page exhausted the inclusive window.
        stop = "exhausted"
        break
      until = boundary
    if relay.requests % 50 == 0:
      print(json.dumps({"requests": relay.requests, "saved": len(ordered_ids)}), flush=True)
  if replay is not None and len(ordered_ids) != len(replay):
    raise RelayError("incomplete_replay")
  if not ordered_ids:
    raise RelayError("empty_corpus")
  return dict(stop=stop, earliest=earliest, latest=latest, initial_until=initial_until, next_until=until)


def main():
  parser = argparse.ArgumentParser(description=__doc__)
  parser.add_argument("--output", type=Path, required=True)
  parser.add_argument("--denylist", type=Path, required=True)
  parser.add_argument("--ids-output", type=Path, required=True)
  parser.add_argument("--manifest", type=Path, required=True)
  mode = parser.add_mutually_exclusive_group()
  mode.add_argument("--until", type=int)
  mode.add_argument("--replay", type=Path)
  args = parser.parse_args()
  started = time.monotonic()
  relay = Relay(started + TIME_LIMIT)
  temporary = args.output / "events.jsonl.zst.part"
  ready = args.output / "READY"
  if ready.exists():
    raise RelayError("output_already_ready")
  args.output.mkdir(parents=True, exist_ok=True)
  deny = set(json.loads(args.denylist.read_text())["pubkeys"])
  if len(deny) != 2 or not all(map(HEX32.fullmatch, deny)):
    raise RelayError("invalid_denylist")
  digest = hashlib.sha256()
  counts = Counter({kind: 0 for kind in KINDS})
  stats = Counter(invalid=0, duplicate=0, denied=0, outside_filter=0, cjk=0, json_bytes=0, content_bytes=0)
  ids = []
  try:
    with temporary.open("xb") as file, zstandard.ZstdCompressor(level=5).stream_writer(file) as writer:
      window = collect(args, deny, relay, writer, digest, counts, stats, ids)
  except (RelayError, TimeoutError) as exc:
    print(
      json.dumps({"stop": str(exc), "saved_unpublished": len(ids), "requests": relay.requests, "errors": relay.errors}),
      flush=True,
    )
    return 1
  finally:
    relay.close()
  args.ids_output.write_text("".join(event_id + "\n" for event_id in ids))
  args.manifest.write_text(f"{digest.hexdigest()}  events.jsonl\n")
  metadata = dict(
    count=len(ids),
    kinds=counts,
    **window,
    stats=stats,
    requests=relay.requests,
    errors=relay.errors,
    elapsed_s=time.monotonic() - started,
    sha256_uncompressed=digest.hexdigest(),
    conditions=dict(
      relay=RELAY,
      kinds=KINDS,
      limit=LIMIT,
      requests_per_s=2,
      max_seconds=TIME_LIMIT,
      target=TARGET,
      excluded_authors=len(deny),
      replay=args.replay is not None,
      pagination="inclusive until with ID deduplication",
    ),
  )
  os.replace(temporary, args.output / "events.jsonl.zst")
  staged_ready = ready.with_suffix(".part")
  staged_ready.write_text(json.dumps(metadata, indent=2) + "\n")
  os.replace(staged_ready, ready)
  print(json.dumps(metadata), flush=True)
  return 0


if __name__ == "__main__":
  try:
    sys.exit(main())
  except (RelayError, OSError, ValueError, KeyError, TypeError) as err:
    print(str(err) if isinstance(err, RelayError) else type(err).__name__, file=sys.stderr)
    sys.exit(1)
