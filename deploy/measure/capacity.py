#!/usr/bin/env python3
"""Private capacity workload and per-cgroup guard."""

import asyncio
import base64
from contextlib import suppress
import json
from pathlib import Path
import re
import secrets
import socket
import struct
import sys
import time

GIB = 1024**3
STOP_BYTES = 27 * GIB // 4  # 6.75 GiB, before the 7 GiB acceptance ceiling.
LOOPBACK = "127.0.0.1"


def write(record):
  print(json.dumps({"epoch": time.time(), **record}, sort_keys=True), flush=True)


def kv(path):
  return {key: int(value) for key, value in (line.split() for line in path.read_text().splitlines())}


def tcp_histogram():
  counts = {}
  for line in Path("/proc/net/tcp").read_text().splitlines()[1:]:
    _, local, remote, state, *_ = line.split()
    # TIME_WAIT may sit on the client half, so record it on either side.
    if local.endswith(":1F90") or local.endswith(":1F91"):
      port = local[-4:]
    elif state == "06" and (remote.endswith(":1F90") or remote.endswith(":1F91")):
      port = remote[-4:]
    else:
      continue
    key = f"{'http' if port == '1F90' else 'ws'}_{state}"
    counts[key] = counts.get(key, 0) + 1
  return counts


def monitor():
  cg = Path("/sys/fs/cgroup")
  proc = None
  for path in Path("/proc").iterdir():
    if path.name.isdecimal():
      with suppress(FileNotFoundError, ProcessLookupError):
        if (path / "comm").read_text().strip() == "argus":
          proc = path
          break
  assert proc is not None
  baseline = kv(cg / "memory.events")
  nofile = next(
    line.split()[3:5] for line in (proc / "limits").read_text().splitlines() if line.startswith("Max open files")
  )
  assert nofile == ["16384", "16384"]
  assert (cg / "cpu.max").read_text().strip() == "400000 100000"
  pressure = ("anon", "file", "sock", "kernel", "pagetables", "slab", "pgscan", "pgsteal", "workingset_refault_file")
  while True:
    mem = {
      name: int((cg / f"memory.{name}").read_text()) for name in ("current", "peak", "max", "swap.current", "swap.max")
    }
    stat = kv(cg / "memory.stat")
    events = kv(cg / "memory.events")
    delta = {key: events[key] - baseline[key] for key in ("oom", "oom_kill")}
    fd = len(list((proc / "fd").iterdir()))
    rss = next(
      int(line.split()[1]) * 1024 for line in (proc / "status").read_text().splitlines() if line.startswith("VmRSS:")
    )
    mapped = (proc / "maps").read_text()
    generations = sorted({int(value) for value in re.findall(r"/snapshots/(\d+)/", mapped)})
    snapshots = Path("/var/lib/argus/snapshots")
    current = int((snapshots / "CURRENT").read_text())
    segments = len(json.loads((snapshots / str(current) / "meta.json").read_text())["segments"])
    stop = (
      max(mem["current"], mem["peak"]) >= STOP_BYTES
      or mem["max"] != 8 * GIB
      or mem["swap.current"]
      or mem["swap.max"]
      or any(delta.values())
      or fd > 8192
    )
    write(
      {
        "phase": "sample",
        "memory": mem,
        "stat": {key: stat[key] for key in pressure},
        "psi": (cg / "memory.pressure").read_text().splitlines(),
        "oom_delta": delta,
        "rss": rss,
        "fd": fd,
        "nofile": [16384, 16384],
        "current_batch": current,
        "mapped_generations": generations,
        "current_segments": segments,
        "tcp": tcp_histogram(),
        "stop": bool(stop),
      }
    )
    if stop:
      return 75
    time.sleep(0.25)


async def connect(port, lane, index):
  address = f"127.{lane}.{index // 64}.1"
  return await asyncio.open_connection(LOOPBACK, port, local_addr=(address, 0))


async def http(query, cursor=None, limit=1, size=None):
  reader, writer = await connect(8080, 82, 0)
  try:
    fields = {"q": query, "limit": limit}
    if cursor:
      fields["cursor"] = cursor
    body = json.dumps(fields).encode()
    if size:
      assert len(body) <= size
      body = body.ljust(size)
    writer.write(
      f"POST /api/search HTTP/1.1\r\nHost: {LOOPBACK}\r\nConnection: close\r\n"
      f"Content-Type: application/json\r\nContent-Length: {len(body)}\r\n\r\n".encode()
      + body
    )
    head = await reader.readuntil(b"\r\n\r\n")
    return int(head.split()[1]), json.loads(await reader.read())
  finally:
    writer.close()


async def scrape():
  reader, writer = await connect(9090, 83, 0)
  try:
    writer.write(b"GET /metrics HTTP/1.0\r\n\r\n")
    raw = (await reader.read()).decode().splitlines()
    return {line.rsplit(" ", 1)[0]: float(line.rsplit(" ", 1)[1]) for line in raw if line.startswith("argus_serve_")}
  finally:
    writer.close()


class WS:
  async def open(self, index, slow):
    self.reader, self.writer = await connect(8081, 84, index)
    if slow:
      self.receive_buffer(32768)
    key = base64.b64encode(secrets.token_bytes(16)).decode()
    self.writer.write(
      f"GET / HTTP/1.1\r\nHost: {LOOPBACK}\r\nUpgrade: websocket\r\n"
      f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
      "Sec-WebSocket-Version: 13\r\n\r\n".encode()
    )
    assert (await self.reader.readuntil(b"\r\n\r\n")).split()[1] == b"101"
    return self

  def receive_buffer(self, size):
    self.writer.get_extra_info("socket").setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, size)

  def send(self, value, size=None):
    data = json.dumps(value, separators=(",", ":")).encode()
    if size:
      assert len(data) <= size
      data = data.ljust(size)
    self.frame(0x81, data)

  def frame(self, opcode, data):
    n = len(data)
    length = (
      bytes([n | 128]) if n < 126 else b"\xfe" + struct.pack("!H", n) if n < 65536 else b"\xff" + struct.pack("!Q", n)
    )
    mask = secrets.token_bytes(4)
    self.writer.write(bytes([opcode]) + length + mask + bytes(value ^ mask[i % 4] for i, value in enumerate(data)))

  async def recv(self):
    while True:
      opcode, size = await self.reader.readexactly(2)
      if size in (126, 127):
        size = int.from_bytes(await self.reader.readexactly(2 if size == 126 else 8), "big")
      data = await self.reader.readexactly(size)
      if opcode == 0x89:
        self.frame(0x8A, data)
        continue
      if opcode == 0x88:
        raise RuntimeError(f"unexpected WS close {int.from_bytes(data[:2], 'big')}")
      assert opcode == 0x81, opcode
      return json.loads(data)

  async def expect(self, frame, tag):
    while True:
      value = await self.recv()
      assert value[1] == tag
      if value[0] == frame:
        return
      assert value[0] == "EVENT" and frame == "EOSE"


async def open_holders(count, offset=0):
  results = []
  for start in range(0, count, 64):
    results.extend(
      await asyncio.gather(*(connect(8080, 81, offset + index) for index in range(start, min(start + 64, count))))
    )
  return [writer for _, writer in results]


async def workload(mode, marker, nip05):
  full = mode == "full"
  ws_count, http_count, live = (4096, 512, 1024) if full else (32, 32, 32)
  active = 16
  slow = 8 if full else 2
  code, page = await http(marker)
  assert code == 200 and page["next_cursor"]
  first_gen = page["generation"]
  seq = (await scrape())["argus_serve_generation_seq"]
  sockets = []
  for start in range(0, ws_count, 32):
    sockets.extend(
      await asyncio.gather(
        *(WS().open(i if full else i * 64, i < slow) for i in range(start, min(start + 32, ws_count)))
      )
    )
  for ws in sockets[slow::64]:
    ws.send(["COUNT", "maximum", {}], 65536)
    await ws.expect("CLOSED", "maximum")
  subscribed = sockets[: live // 2]
  for i, ws in enumerate(subscribed):
    ws.send(["REQ", "one", {"search": marker + " live:true", "limit": 0}])
    await ws.expect("EOSE", "one")
    ws.send(["REQ", "two", {"search": marker + " live:true", "limit": 2 if i < slow else 0}])
    if i >= slow:
      await ws.expect("EOSE", "two")
  assert (await scrape())["argus_serve_registered_subscriptions"] == live
  holders = await open_holders(http_count)
  await asyncio.sleep(0.1)
  tcp = tcp_histogram()
  assert tcp.get("ws_01") == ws_count and tcp.get("http_01") == http_count, tcp
  write({"phase": "full", "tcp": tcp, "live": live, "max_ws_input": 65536, "slow_readers": slow})
  for writer in holders:
    writer.close()

  done = asyncio.Event()
  ready = asyncio.Event()
  cursor_ready = asyncio.Event()
  cursor_result = asyncio.get_running_loop().create_future()

  async def hold():
    # Reserve 16 slots for searches (including the cursor) and one for
    # NIP-05. Rotate short groups before their header deadline.
    ongoing = await open_holders(http_count - active - 1)
    groups = list(range(0, len(ongoing), 16))
    ready.set()
    try:
      while not done.is_set():
        for start in groups:
          with suppress(TimeoutError):
            await asyncio.wait_for(done.wait(), 2.5 / len(groups))
          if done.is_set():
            return
          group = ongoing[start : start + 16]
          for writer in group:
            writer.close()
          await asyncio.gather(*(writer.wait_closed() for writer in group))
          ongoing[start : start + len(group)] = await open_holders(len(group), start)
    finally:
      for writer in ongoing:
        writer.close()

  async def search(index):
    count = 0
    while not done.is_set():
      if index == 0 and cursor_ready.is_set() and not cursor_result.done():
        cursor_result.set_result(await http(marker, cursor=page["next_cursor"]))
        continue
      status, _ = await http(marker, limit=2, size=16384)
      assert status == 200
      count += 1
    return count

  async def maximum_ws():
    count = 0
    # Do not burn the per-IP WS byte budget on one synthetic client.
    spares = sockets[live // 2 :: 64 if full else 1]
    while not done.is_set():
      ws = spares[count % len(spares)]
      ws.send(["COUNT", "maximum", {}], 65536)
      await ws.expect("CLOSED", "maximum")
      count += 1
      await asyncio.sleep(0.2)
    return count

  async def resolve():
    count = 0
    code_needed = 200 if nip05 else 422
    while not done.is_set():
      name = (nip05 or "probe-{n}@nip05.invalid").replace("{n}", str(count))
      status, response = await http("from:" + name)
      assert status == code_needed, (status, response.get("code"))
      if not nip05:
        assert response["code"] == "nip05_unresolved"
      count += 1
      await asyncio.sleep(0.2)
    return count

  async with asyncio.TaskGroup() as group:
    group.create_task(hold())
    await ready.wait()
    searches = [group.create_task(search(index)) for index in range(active)]
    resolutions = group.create_task(resolve())
    maximums = group.create_task(maximum_ws())
    await asyncio.sleep(0.1)
    print("READY", file=sys.stderr, flush=True)
    while (await scrape())["argus_serve_generation_seq"] == seq:
      await asyncio.sleep(0.05)
    adopted_tcp = tcp_histogram()
    assert adopted_tcp.get("ws_01") == ws_count, adopted_tcp
    cursor_ready.set()
    status, continued = await cursor_result
    assert status == 200 and continued["generation"] == first_gen
    write(
      {
        "phase": "adopted",
        "tcp": adopted_tcp,
        "live": live,
        "old_batch": first_gen["batch"],
        "new_sequence": (await scrape())["argus_serve_generation_seq"],
        "max_http_input": 16384,
        "http_workers": active,
        "prior_cursor": True,
      }
    )
    for ws in subscribed[:slow]:
      ws.receive_buffer(65536)
    await asyncio.gather(*(ws.expect("EOSE", "two") for ws in subscribed[:slow]))
    done.set()
  assert all(task.result() for task in searches)
  assert resolutions.result() > 0 and maximums.result() > 0
  for ws in sockets:
    ws.writer.close()
  write(
    {
      "phase": "close",
      "tcp": tcp_histogram(),
      "http_searches": sum(t.result() for t in searches),
      "nip05_completions": resolutions.result(),
      "nip05_positive": bool(nip05),
      "max_ws_inputs": maximums.result(),
    }
  )
  await asyncio.sleep(0.5)
  final = await scrape()
  assert final["argus_serve_registered_subscriptions"] == 0
  write({"phase": "released", "tcp": tcp_histogram(), "live": 0})


if __name__ == "__main__":
  if sys.argv[1:] == ["monitor"]:
    sys.exit(monitor())
  mode, marker, nip05 = sys.argv[1:]
  asyncio.run(asyncio.wait_for(workload(mode, marker, nip05), 240))
