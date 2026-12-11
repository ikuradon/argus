import hashlib
import io
from collections import Counter
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from coincurve import PrivateKey

from corpus import collect, encode, verified


def signed_event(timestamp, content):
  key = PrivateKey(bytes.fromhex("00" * 31 + "01"))
  author = key.public_key_xonly.format().hex()
  tags = [["t", "テスト"]]
  digest = hashlib.sha256(encode([0, author, timestamp, 1, tags, content])).digest()
  return {
    "id": digest.hex(),
    "pubkey": author,
    "created_at": timestamp,
    "kind": 1,
    "tags": tags,
    "content": content,
    "sig": key.sign_schnorr(digest, aux_randomness=b"").hex(),
  }


class CorpusTests(unittest.TestCase):
  def test_signed_unicode_is_accepted_and_tampering_is_rejected(self):
    content = '検証 "\\😀\t\n\u2028'
    event = signed_event(1, content)
    self.assertEqual(verified(event), event)
    for changes in (
      {"content": content + "x"},
      {"sig": "00" * 64},
      {"id": "00" * 32},
      {"created_at": True},
      {"content": "\ud800"},
    ):
      with self.subTest(field=list(changes)):
        self.assertIsNone(verified(event | changes))

  @patch("corpus.TARGET", 4)
  def test_inclusive_boundary_can_contain_a_new_event(self):
    newer = signed_event(12, "newer")
    boundary_a = signed_event(10, "boundary a")
    boundary_b = signed_event(10, "boundary b")
    older = signed_event(9, "older")
    requests = []

    def page(filters):
      requests.append(filters)
      if len(requests) == 1:
        return [newer, boundary_a]
      return [boundary_a, boundary_b, older]

    ids = []
    stats = Counter()
    outcome = collect(
      SimpleNamespace(until=12, replay=None),
      set(),
      SimpleNamespace(page=page, requests=1),
      io.BytesIO(),
      hashlib.sha256(),
      Counter(),
      stats,
      ids,
    )
    self.assertEqual(requests, [{"until": 12}, {"until": 10}])
    self.assertEqual(ids, [event["id"] for event in (newer, boundary_a, boundary_b, older)])
    self.assertEqual(stats["duplicate"], 1)
    self.assertEqual(outcome["stop"], "target")


if __name__ == "__main__":
  unittest.main()
