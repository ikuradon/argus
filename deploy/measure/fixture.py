#!/usr/bin/env python3
"""Emit one signed, local-only kind 1 measurement event."""

import hashlib
import json
import secrets
import sys
import time


P = 2**256 - 2**32 - 977
N = 0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141
G = (
  0x79BE667EF9DCBBAC55A06295CE870B07029BFCDB2DCE28D959F2815B16F81798,
  0x483ADA7726A3C4655DA4FBFC0E1108A8FD17B448A68554199C47D08FFB10D4B8,
)


def add(a, b):
  if a is None:
    return b
  if b is None:
    return a
  x, y = a
  u, v = b
  if x == u and (y + v) % P == 0:
    return None
  slope = (3 * x * x * pow(2 * y, -1, P) if a == b else (v - y) * pow(u - x, -1, P)) % P
  x3 = (slope * slope - x - u) % P
  return x3, (slope * (x - x3) - y) % P


def multiply(scalar):
  point, total = G, None
  while scalar:
    if scalar & 1:
      total = add(total, point)
    point = add(point, point)
    scalar >>= 1
  return total


def octets(value):
  return value.to_bytes(32, "big")


def digest(value):
  return hashlib.sha256(value).digest()


text = sys.argv[1]
count = int(sys.argv[2])
if not 1 <= count <= 100:
  raise SystemExit("fixture count must be 1–100")
content_bytes = int(sys.argv[3]) if len(sys.argv) > 3 else 0
if not 0 <= content_bytes <= 65536:
  raise SystemExit("fixture content size must be 0–65536")
created = int(time.time())
key = secrets.randbelow(N - 1) + 1
x, y = multiply(key)
if y & 1:
  key = N - key
pubkey = octets(x).hex()
tag = digest(b"BIP0340/challenge")
tags = [["expiration", str(created + 3600)]]
for index in range(count):
  content = f"{text} event {index}"
  if content_bytes:
    content += '"' * (content_bytes - len(content.encode()))
  event = digest(json.dumps([0, pubkey, created, 1, tags, content], separators=(",", ":")).encode())
  nonce = secrets.randbelow(N - 1) + 1
  r, ry = multiply(nonce)
  if ry & 1:
    nonce = N - nonce
  challenge = int.from_bytes(digest(tag + tag + octets(r) + octets(x) + event), "big") % N
  sig = octets(r) + octets((nonce + challenge * key) % N)
  print(
    json.dumps(
      {
        "id": event.hex(),
        "pubkey": pubkey,
        "created_at": created,
        "kind": 1,
        "tags": tags,
        "content": content,
        "sig": sig.hex(),
      },
      separators=(",", ":"),
    )
  )
