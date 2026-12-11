"""Run the ruri-v3 ONNX graph, tokenizer and pooling on CPU."""

import hashlib
import json
import resource

import numpy as np
import onnxruntime as ort
from tokenizers import Tokenizer


DOCUMENT = "検索文書: "
QUERY = "検索クエリ: "


def sha256(path):
  with path.open("rb") as stream:
    return hashlib.file_digest(stream, "sha256").hexdigest()


def dump(path, data):
  path.write_text(json.dumps(data, indent=2, ensure_ascii=False, allow_nan=False) + "\n")


def percentiles(values):
  return {f"p{q}": float(np.percentile(values, q)) for q in (0, 50, 90, 95, 99, 100)}


def rss_mib():
  return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024


def pool(hidden, mask):
  mask = mask.astype(np.float32, copy=False)
  summed = np.einsum("bsd,bs->bd", hidden, mask)
  mean = summed / mask.sum(axis=1, keepdims=True)
  return mean / np.maximum(np.linalg.norm(mean, axis=1, keepdims=True), 1e-12)


class Encoder:
  def __init__(self, model, tokenizer, threads, max_tokens):
    self.tokenizer = Tokenizer.from_file(str(tokenizer))
    self.tokenizer.no_padding()
    self.tokenizer.enable_truncation(max_tokens)
    options = ort.SessionOptions()
    options.intra_op_num_threads = threads
    options.inter_op_num_threads = 1
    options.execution_mode = ort.ExecutionMode.ORT_SEQUENTIAL
    options.add_session_config_entry("session.intra_op.allow_spinning", "0")
    options.enable_cpu_mem_arena = False
    self.session = ort.InferenceSession(str(model), sess_options=options, providers=["CPUExecutionProvider"])
    self.pad_id = self.tokenizer.token_to_id("<pad>")
    if self.pad_id is None:
      raise RuntimeError("tokenizer has no <pad> token")
    if {x.name for x in self.session.get_inputs()} != {"input_ids", "attention_mask"}:
      raise RuntimeError("unexpected ONNX input schema")
    if "last_hidden_state" not in {x.name for x in self.session.get_outputs()}:
      raise RuntimeError("unexpected ONNX output schema")

  def tokenize(self, texts):
    return [token.ids for token in self.tokenizer.encode_batch(texts)]

  def inputs(self, sequences):
    shape = (len(sequences), max(map(len, sequences)))
    tokens = np.full(shape, self.pad_id, dtype=np.int64)
    mask = np.zeros(shape, dtype=np.int64)
    for row, ids in enumerate(sequences):
      tokens[row, : len(ids)] = ids
      mask[row, : len(ids)] = 1
    return {"input_ids": tokens, "attention_mask": mask}

  def evaluate(self, arrays):
    [hidden] = self.session.run(["last_hidden_state"], arrays)
    return pool(hidden, arrays["attention_mask"])

  def encode(self, texts, batch):
    lengths = self.tokenize(texts)
    order = sorted(range(len(lengths)), key=lambda row: len(lengths[row]))
    vectors = None
    for cursor in range(0, len(order), batch):
      rows = order[cursor : cursor + batch]
      embedded = self.evaluate(self.inputs([lengths[row] for row in rows]))
      if vectors is None:
        vectors = np.empty((len(texts), embedded.shape[1]), dtype=np.float32)
      vectors[rows] = embedded
    return vectors


def read_sample(path, count=2000):
  with path.open(encoding="utf-8") as stream:
    rows = [json.loads(line) for line in stream]
  if len(rows) != count or len({row["id"] for row in rows}) != count:
    raise ValueError(f"sample must contain {count} distinct event IDs")
  return rows
