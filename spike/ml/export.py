"""Export the 70m PyTorch weights and quantize the transformer linear layers."""

import argparse
from pathlib import Path

from onnxruntime.quantization import QuantType, quantize_dynamic
import torch
from transformers import AutoModel


class HiddenStates(torch.nn.Module):
  def __init__(self, model):
    super().__init__()
    self.model = model

  def forward(self, input_ids, attention_mask):
    return self.model(input_ids=input_ids, attention_mask=attention_mask).last_hidden_state


def main():
  parser = argparse.ArgumentParser(description=__doc__)
  parser.add_argument("directory", type=Path)
  parser.add_argument("--quantize-only", choices=("all-reduced", "matmul-reduced"))
  args = parser.parse_args()
  torch.set_num_threads(4)
  output = args.directory / "onnx"
  output.mkdir(exist_ok=True)
  if args.quantize_only:
    operators = ["MatMul", "Gather"] if args.quantize_only == "all-reduced" else ["MatMul"]
    quantize_dynamic(
      output / "model.onnx",
      output / f"model_int8_{args.quantize_only}.onnx",
      op_types_to_quantize=operators,
      weight_type=QuantType.QInt8,
      per_channel=True,
      reduce_range=True,
    )
    return
  model = AutoModel.from_pretrained(
    args.directory / "source", local_files_only=True, attn_implementation="eager"
  ).eval()
  model.config.reference_compile = False
  inputs = torch.ones((2, 32), dtype=torch.long)
  names = ["input_ids", "attention_mask", "last_hidden_state"]
  with torch.no_grad():
    torch.onnx.export(
      HiddenStates(model),
      (inputs, inputs),
      output / "model.onnx",
      input_names=names[:2],
      output_names=names[2:],
      dynamo=False,
      dynamic_axes={name: {0: "batch_size", 1: "sequence_length"} for name in names},
      opset_version=17,
      do_constant_folding=True,
    )
  del model
  quantize_dynamic(
    output / "model.onnx",
    output / "model_int8.onnx",
    op_types_to_quantize=["MatMul", "Gather"],
    weight_type=QuantType.QInt8,
    per_channel=True,
  )


if __name__ == "__main__":
  main()
