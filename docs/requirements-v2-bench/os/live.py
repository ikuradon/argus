# Live client: N live:true NIP-50 subscriptions over the query mix on M WebSocket connections.
#   live.py <bodies.jsonl> <ws host:port> <subs> <per_conn> <seconds> <events_out.tsv>
# Opens the subscriptions (waits for every EOSE), then records every live EVENT (receive time, sub,
# event id) until <seconds> have passed. Prints a summary (no ids or text) on stdout; the per-event
# file stays local (it is joined with the publisher log by id, then deleted).
import asyncio, base64, json, os, struct, sys, time

bodies = [json.loads(line) for line in open(sys.argv[1]) if line.strip()]
queries = [b["q"] for b in bodies if b["mode"] == "new"]
host, port = sys.argv[2].split(":")
SUBS, PER, SECONDS, OUT = int(sys.argv[3]), int(sys.argv[4]), float(sys.argv[5]), sys.argv[6]


async def ws_connect():
  r, w = await asyncio.open_connection(host, int(port), limit=2**24)
  key = base64.b64encode(os.urandom(16)).decode()
  w.write(
    (
      f"GET / HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
      f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    ).encode()
  )
  head = await r.readuntil(b"\r\n\r\n")
  if b" 101 " not in head.split(b"\r\n")[0]:
    raise RuntimeError(head.split(b"\r\n")[0])
  return r, w


def frame(op, payload):
  mask = os.urandom(4)
  n = len(payload)
  h = bytes([0x80 | op])
  if n < 126:
    h += bytes([0x80 | n])
  elif n < 65536:
    h += bytes([0x80 | 126]) + struct.pack(">H", n)
  else:
    h += bytes([0x80 | 127]) + struct.pack(">Q", n)
  return h + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload))


async def recv(r, w):
  data, first = b"", None
  while True:
    b0, b1 = await r.readexactly(2)
    op, n = b0 & 0x0F, b1 & 0x7F
    if n == 126:
      (n,) = struct.unpack(">H", await r.readexactly(2))
    elif n == 127:
      (n,) = struct.unpack(">Q", await r.readexactly(8))
    payload = await r.readexactly(n)
    if op == 9:
      w.write(frame(10, payload))
      continue
    if op == 8:
      return None
    if op in (1, 2):
      first = op
    data += payload
    if b0 & 0x80 and first:
      return data.decode()


stats = {"eose": 0, "closed": {}, "events_live": 0, "events_initial": 0, "conn_closed": 0}
records = []


async def connection(c, subs):
  r, w = await ws_connect()
  pending = set()
  for s in subs:
    sid = f"s{s}"
    q = queries[s % len(queries)]
    q = f"({q})" if " OR " in q else q  # live: must sit in the top-level AND
    w.write(frame(1, json.dumps(["REQ", sid, {"search": q + " live:true", "limit": 1}]).encode()))
    pending.add(sid)
  await w.drain()
  done = asyncio.Event()
  end = None

  async def reader():
    nonlocal end
    while True:
      m = await recv(r, w)
      if m is None:
        stats["conn_closed"] += 1
        return
      t = time.time()
      msg = json.loads(m)
      if msg[0] == "EOSE":
        stats["eose"] += 1
        pending.discard(msg[1])
        if not pending:
          done.set()
      elif msg[0] == "CLOSED":
        stats["closed"][msg[2]] = stats["closed"].get(msg[2], 0) + 1
        pending.discard(msg[1])
        if not pending:
          done.set()
      elif msg[0] == "EVENT":
        if msg[1] in pending:
          stats["events_initial"] += 1
        else:
          stats["events_live"] += 1
          records.append((t, msg[1], msg[2]["id"]))

  task = asyncio.create_task(reader())
  await done.wait()
  return task, w


async def main():
  t0 = time.time()
  conns = []
  for c in range(0, SUBS, PER):
    conns.append(await connection(c, range(c, min(c + PER, SUBS))))
  ready = time.time()
  print(json.dumps({"ready_s": round(ready - t0, 1), "connections": len(conns), **stats}), flush=True)
  open(OUT + ".ready", "w").write(str(ready))
  await asyncio.sleep(SECONDS)
  with open(OUT, "w") as f:
    for t, s, i in records:
      f.write(f"{t}\t{s}\t{i}\n")
  print(json.dumps({"after_s": SECONDS, **stats}), flush=True)
  for task, w in conns:
    task.cancel()
    w.close()


asyncio.run(main())
