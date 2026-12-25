"""The official laya package's answers and token rows for the parity input (design §10).

Usage: python -I reference.py MODEL_DIR fp32|int8 MAX_LEN INPUT OUTPUT
MODEL_DIR is the exported multilingual ONNX directory (model.onnx, model.int8.onnx); the
checkpoint files come from the Hugging Face cache (HF_HOME, HF_HUB_OFFLINE=1).
"""

import json
import os
import sys

Q_SPAM = {"type": "noul", "instructions": "Is `post` spam, advertising, a scam or a follow-for-follow request?"}
Q_NSFW = {"type": "noul", "instructions": "Is `post` sexual or adult (18+) content, or an advertisement for it?"}
QUESTIONS = {"spam": Q_SPAM, "nsfw": Q_NSFW}
REVISION = "ed6524f5ce8961e6b8dbd25004fa9b8ac8e80ec5"


def main():
  directory, precision, max_len, source, target = sys.argv[1:6]
  max_len = int(max_len)
  import onnxruntime as ort
  from laya.onnx_agent import ONNXAgent

  graph = os.path.join(directory, "model.onnx" if precision == "fp32" else "model.int8.onnx")
  agent = ONNXAgent("convaiinnovations/laya", subfolder="multilingual", onnx_path=graph, revision=REVISION)
  options = ort.SessionOptions()
  options.graph_optimization_level = ort.GraphOptimizationLevel.ORT_ENABLE_ALL
  options.intra_op_num_threads = 1
  options.inter_op_num_threads = 1
  agent.session = ort.InferenceSession(graph, sess_options=options, providers=["CPUExecutionProvider"])
  ids = list(QUESTIONS)
  internal = {qid: agent._to_internal(QUESTIONS[qid]) for qid in ids}
  head_max_len = agent.cfg.get("head_max_len", 192)
  with open(source, encoding="utf-8") as lines, open(target, "w", encoding="utf-8") as out:
    for line in lines:
      state = {"post": json.loads(line)["text"]}
      rows = agent._encode_state(state, ids, internal, max_len, head_max_len)
      answers = agent.predict(state, QUESTIONS, max_len=max_len)["answers"]
      # `noul` is P(true) rounded to 4 places (at most 5e-5 off), far inside the 1e-3 bound.
      out.write(
        json.dumps(
          {
            "ids": [row["ids"] for row in rows],
            "spam": answers["spam"]["noul"],
            "nsfw": answers["nsfw"]["noul"],
          }
        )
        + "\n"
      )


if __name__ == "__main__":
  main()
