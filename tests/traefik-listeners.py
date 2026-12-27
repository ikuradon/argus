"""Validate the Argus file-provider routes with a loopback-only Traefik."""

import base64
from contextlib import closing, ExitStack
import hashlib
from http.client import HTTPSConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import socket
import os
import ssl
import subprocess
from tempfile import TemporaryDirectory
from threading import Event, Lock, Thread
from time import monotonic, sleep


DEPLOY = Path(__file__).resolve().parents[1] / "deploy"
HOST = "search.yabu.me"  # Host header only. All connections use loopback.
IMAGE = os.environ.get("ARGUS_TRAEFIK_IMAGE", "traefik:v3.7.1")
TLS = ssl._create_unverified_context()  # Isolated Traefik's generated certificate.


class Origin(BaseHTTPRequestHandler):
  protocol_version = "HTTP/1.1"

  def log_message(self, *args):
    pass

  def do_GET(self):
    if self.headers.get("Upgrade") == "websocket" and self.server.name == "ws":
      key = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
      accept = base64.b64encode(hashlib.sha1(key.encode()).digest()).decode()
      self.send_response(101)
      self.send_header("Upgrade", "websocket")
      self.send_header("Connection", "Upgrade")
      self.send_header("Sec-WebSocket-Accept", accept)
      self.end_headers()
      self.wfile.write(b"\x81\x02ws")
      self.close_connection = True
      self.server.stopped.wait(30)
      return
    if self.path.startswith("/assets/slow") or self.headers.get("X-Hold"):
      with self.server.lock:
        self.server.inflight += 1
      self.server.release.wait(25)
      with self.server.lock:
        self.server.inflight -= 1
    body = self.server.name.encode()
    self.send_response(400 if self.headers.get("Upgrade") else 200)
    self.send_header("Content-Length", str(len(body)))
    self.end_headers()
    self.wfile.write(body)

  do_POST = do_OPTIONS = do_GET


def request(port, host, method="GET", path="/", headers=None, timeout=2):
  with closing(HTTPSConnection("127.0.0.1", port, context=TLS, timeout=timeout)) as conn:
    conn.request(method, path, headers={"Host": host, **(headers or {})})
    response = conn.getresponse()
    return response.status, response.read()


def websocket(port, stack):
  sock = stack.enter_context(TLS.wrap_socket(socket.create_connection(("127.0.0.1", port), 2)))
  sock.sendall(
    f"GET / HTTP/1.1\r\nHost: {HOST}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n"
    "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n".encode()
  )
  stream = stack.enter_context(sock.makefile("rb"))
  status = int(stream.readline().split()[1])
  while stream.readline().strip():
    pass
  return status, stream


def eventually(check):
  deadline = monotonic() + 15
  while monotonic() < deadline:
    try:
      if check():
        return
    except OSError:
      pass
    sleep(0.1)
  raise AssertionError("Traefik did not adopt the expected routes")


def docker(*args, **kwargs):
  return subprocess.run(["docker", *args], text=True, **kwargs)


def hold(port, origin, count, method, path, headers=None):
  """Starts `count` requests that the origin keeps open, and waits until all are in flight."""
  results = []
  threads = [
    Thread(
      target=lambda i=i: results.append(request(port, HOST, method, path.format(i), headers, timeout=30)[0]),
      daemon=True,
    )
    for i in range(count)
  ]
  origin.release.clear()
  for thread in threads:
    thread.start()
  deadline = monotonic() + 10
  while origin.inflight < count and monotonic() < deadline:
    sleep(0.05)
  assert origin.inflight == count, f"expected {count} requests in flight, saw {origin.inflight}"
  return threads, results


def static_routes(port, origin):
  html = {"Accept": "text/html,application/xhtml+xml"}
  for path in (
    "/assets/app.js",
    "/assets/app.css",
    "/favicon.svg",
    "/apple-touch-icon.png",
    "/og.jpg",
    "/THIRD_PARTY.txt",
    "/opensearch.xml",
    "/stats",
  ):
    assert request(port, HOST, path=path) == (200, b"http"), path
  assert request(port, HOST, path="/", headers=html) == (200, b"http")
  # a card link (`/?q=…`) is the page itself
  assert request(port, HOST, path="/?q=%E7%8C%AB", headers=html) == (200, b"http")
  assert request(port, HOST, "OPTIONS", "/")[0] == 200
  # closed route: HEAD, other methods, unpublished paths, and other hosts
  assert request(port, HOST, "HEAD", "/")[0] == 418
  assert request(port, HOST, "HEAD", "/assets/app.js")[0] == 418
  assert request(port, HOST, "POST", "/assets/app.js")[0] == 418
  assert request(port, HOST, "GET", "/api/search")[0] == 418
  assert request(port, HOST, "GET", "/nope")[0] == 418
  for method, path in (("HEAD", "/stats"), ("POST", "/stats"), ("GET", "/stats/"), ("GET", "/stats.html")):
    assert request(port, HOST, method, path)[0] == 418, f"{method} {path}"
  assert request(port, HOST, "GET", "/og.png")[0] == 418
  assert request(port, "other.example", path="/assets/app.js")[0] == 404
  # slow static responses fill the static budget (8) but leave the API budget (16) alone
  threads, results = hold(port, origin, 8, "GET", "/assets/slow{}.js")
  assert request(port, HOST, path="/assets/app.js")[0] == 429, "the 9th static request must be refused"
  assert request(port, HOST, "POST", "/api/search") == (200, b"http")
  assert request(port, HOST, path="/", headers={"Accept": "application/nostr+json"}) == (200, b"http")
  origin.release.set()
  for thread in threads:
    thread.join(30)
  assert results == [200] * 8
  # ... and the reverse: 16 slow API requests leave static files available
  threads, results = hold(port, origin, 16, "POST", "/api/search", {"X-Hold": "1"})
  assert request(port, HOST, "POST", "/api/search")[0] == 429, "the 17th API request must be refused"
  assert request(port, HOST, path="/assets/app.js") == (200, b"http")
  assert request(port, HOST, path="/", headers=html) == (200, b"http")
  origin.release.set()
  for thread in threads:
    thread.join(30)
  assert results == [200] * 16


def stats_route(port, origin):
  assert request(port, HOST, path="/api/stats") == (200, b"http")
  assert request(port, HOST, path="/api/stats?x=1") == (200, b"http")
  for method, path in (("HEAD", "/api/stats"), ("POST", "/api/stats"), ("GET", "/api/stats/")):
    assert request(port, HOST, method, path)[0] == 418, f"{method} {path}"
  assert request(port, "other.example", path="/api/stats")[0] == 404
  # slow readers of the statistics fill their own budget (8), not that of the searches or of the page
  threads, results = hold(port, origin, 8, "GET", "/api/stats", {"X-Hold": "1"})
  assert request(port, HOST, path="/api/stats")[0] == 429, "the 9th request for the statistics must be refused"
  assert request(port, HOST, "POST", "/api/search") == (200, b"http")
  assert request(port, HOST, path="/stats") == (200, b"http")
  origin.release.set()
  for thread in threads:
    thread.join(30)
  assert results == [200] * 8


def main():
  with ExitStack() as stack:
    root = Path(stack.enter_context(TemporaryDirectory(prefix="argus-traefik-", dir="/var/tmp")))
    root.chmod(0o755)
    origins = {}
    for name in ("http", "ws", "control"):
      origin = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), Origin))
      origin.name, origin.stopped = name, Event()
      origin.release, origin.lock, origin.inflight = Event(), Lock(), 0
      Thread(target=origin.serve_forever, daemon=True).start()
      stack.callback(origin.shutdown)
      stack.callback(origin.stopped.set)
      origins[name] = origin
    for filename in ("traefik-http.public.yaml", "traefik-closed.yaml", "traefik-dynamic.yaml"):
      contents = (DEPLOY / filename).read_text()
      for name, prod_port in (("http", 8080), ("ws", 8081)):
        contents = contents.replace(f"10.88.0.3:{prod_port}", f"127.0.0.1:{origins[name].server_port}")
      (root / filename).write_text(contents)
    (root / "control.yaml").write_text(
      "http:\n  routers:\n    control:\n      rule: Host(`control.localhost`)\n"
      "      entryPoints: [websecure]\n      tls: {}\n      service: control\n"
      "  services:\n    control:\n      loadBalancer:\n        servers:\n"
      f"          - url: http://127.0.0.1:{origins['control'].server_port}\n"
    )
    with closing(socket.socket()) as reserved:
      reserved.bind(("127.0.0.1", 0))
      port = reserved.getsockname()[1]
    name = root.name
    docker(
      "run",
      "-d",
      "--rm",
      "--name",
      name,
      "--network",
      "host",
      "-v",
      f"{root}:/dynamic:ro",
      IMAGE,
      f"--entryPoints.websecure.address=127.0.0.1:{port}",
      "--providers.file.directory=/dynamic",
      "--providers.file.watch=true",
      check=True,
      stdout=subprocess.DEVNULL,
    )
    stack.callback(docker, "rm", "-f", name, stdout=subprocess.DEVNULL)
    try:
      eventually(lambda: request(port, "control.localhost") == (200, b"control"))
      assert request(port, HOST, headers={"Accept": "application/nostr+json"}) == (200, b"http")
      for path in ("/api/search", "/api/query/parse", "/api/aggregate"):
        assert request(port, HOST, "POST", path) == (200, b"http")
      status, stream = websocket(port, stack)
      assert status == 101, f"WSS must reach the WS port, got {status}"
      assert stream.read(4) == b"\x81\x02ws"

      static_routes(port, origins["http"])
      stats_route(port, origins["http"])

      (root / "traefik-http.public.yaml").unlink()
      eventually(lambda: request(port, HOST)[0] == 418)
      for path in ("/assets/app.js", "/favicon.svg", "/og.jpg", "/opensearch.xml", "/stats", "/api/stats"):
        assert request(port, HOST, path=path)[0] == 418, "withdrawing the public file must close every route"
      with ExitStack() as closed:
        assert websocket(port, closed)[0] == 418
      origins["ws"].stopped.set()
      assert stream.read(1) == b"", "stopping the WS origin must close the established session"
      assert request(port, "control.localhost") == (200, b"control")
      print(
        f"Traefik {IMAGE}: HTTP, static and WSS routed separately, static/API/statistics budgets independent, withdrawal 418, WS stop, control Host 200"
      )
    except BaseException:
      docker("logs", name)
      raise


if __name__ == "__main__":
  main()
