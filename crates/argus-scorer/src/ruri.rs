//! ruri-v3 embeddings (design §5.2, §5.7, §6.5, §7.2): documents in the scorer (from
//! mapping 6), queries in serve.
//!
//! Input: the R3-cleaned text with the document prefix (a query: its words with the query
//! prefix, not cleaned), at most 128 tokens with the special tokens; mean pooling over every token, L2-normalized (as the
//! first study did); stored as int8 with one scale per vector: `q = round(v / s)`,
//! `s = max|v| / 127`, so `v ≈ q × s`.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail};
use ort::{
  session::{Session, builder::PrepackedWeights},
  value::Tensor,
};
use tokenizers::{Tokenizer, TruncationParams};

use crate::laya::Precision;

/// The document prefix of ruri-v3 (`検索文書: `).
pub const DOCUMENT_PREFIX: &str = "検索文書: ";
/// The query prefix of ruri-v3 (`検索クエリ: `).
pub const QUERY_PREFIX: &str = "検索クエリ: ";

/// What the workers of one graph share: the graph's path and its prepacked weights.
pub struct Shared {
  pub directory: PathBuf,
  pub precision: Precision,
  prepacked: PrepackedWeights,
}

impl Shared {
  pub fn new(directory: &Path, precision: Precision) -> Self {
    Self {
      directory: directory.to_owned(),
      precision,
      prepacked: PrepackedWeights::new(),
    }
  }

  /// The graph file of the precision (`model.onnx` or `model_int8.onnx`).
  pub fn graph(&self) -> PathBuf {
    self.directory.join(graph_name(self.precision))
  }

  /// One embedder for one worker, one intra-op thread (design §8.3).
  pub fn embedder(&self) -> anyhow::Result<Embedder> {
    Embedder::load(&self.directory, self.precision, Some(&self.prepacked))
  }
}

fn graph_name(precision: Precision) -> &'static str {
  match precision {
    Precision::Fp32 => "model.onnx",
    Precision::Int8 => "model_int8.onnx",
  }
}
/// Tokens per document, special tokens included.
pub const MAX_TOKENS: usize = 128;

pub struct Embedder {
  tokenizer: Tokenizer,
  session: Session,
}

impl Embedder {
  /// `directory` holds `tokenizer.json` and `model.onnx` (fp32) or `model_int8.onnx`.
  pub fn new(directory: &Path, precision: Precision) -> anyhow::Result<Self> {
    Self::load(directory, precision, None)
  }

  fn load(
    directory: &Path,
    precision: Precision,
    prepacked: Option<&PrepackedWeights>,
  ) -> anyhow::Result<Self> {
    let mut tokenizer = Tokenizer::from_file(directory.join("tokenizer.json"))
      .map_err(|error| anyhow!("cannot load the ruri tokenizer: {error}"))?;
    tokenizer.with_padding(None);
    tokenizer
      .with_truncation(Some(TruncationParams {
        max_length: MAX_TOKENS,
        ..Default::default()
      }))
      .map_err(|error| anyhow!("cannot configure the ruri tokenizer: {error}"))?;
    let session = crate::onnx_session(&directory.join(graph_name(precision)), prepacked)?;
    Ok(Self { tokenizer, session })
  }

  /// The normalized embedding of one cleaned, non-empty document.
  pub fn embed(&mut self, cleaned: &str) -> anyhow::Result<Vec<f32>> {
    self.run(&format!("{DOCUMENT_PREFIX}{cleaned}"))
  }

  /// The normalized embedding of a query's text.
  pub fn embed_query(&mut self, text: &str) -> anyhow::Result<Vec<f32>> {
    self.run(&format!("{QUERY_PREFIX}{text}"))
  }

  fn run(&mut self, input: &str) -> anyhow::Result<Vec<f32>> {
    let encoding = self
      .tokenizer
      .encode(input, true)
      .map_err(|error| anyhow!("ruri tokenizer: {error}"))?;
    let ids: Vec<i64> = encoding.get_ids().iter().map(|&id| i64::from(id)).collect();
    if ids.is_empty() {
      bail!("ruri tokenizer gave no tokens");
    }
    let width = ids.len();
    let outputs = self
      .session
      .run(ort::inputs![
        "input_ids" => Tensor::from_array(([1, width], ids))?,
        "attention_mask" => Tensor::from_array(([1, width], vec![1i64; width]))?,
      ])
      .map_err(|error| anyhow!("ruri inference: {error}"))?;
    let (shape, hidden) = outputs["last_hidden_state"]
      .try_extract_tensor::<f32>()
      .map_err(|error| anyhow!("ruri output: {error}"))?;
    let dimensions = usize::try_from(*shape.last().unwrap_or(&0)).unwrap_or(0);
    if dimensions == 0 || hidden.len() < width * dimensions {
      bail!("unexpected ruri output shape");
    }
    let mut pooled = vec![0f32; dimensions];
    for token in hidden[..width * dimensions].chunks_exact(dimensions) {
      for (sum, value) in pooled.iter_mut().zip(token) {
        *sum += value;
      }
    }
    let inverse = 1.0 / width as f32;
    pooled.iter_mut().for_each(|value| *value *= inverse);
    let norm = pooled.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-12);
    pooled.iter_mut().for_each(|value| *value /= norm);
    Ok(pooled)
  }
}

/// int8 with one scale: `(q, s)`, `v ≈ q × s`. A zero vector has scale 0.
pub fn quantize(vector: &[f32]) -> (Vec<i8>, f32) {
  let top = vector.iter().fold(0f32, |top, value| top.max(value.abs()));
  if top == 0.0 || !top.is_finite() {
    return (vec![0; vector.len()], 0.0);
  }
  let scale = top / 127.0;
  let values = vector
    .iter()
    .map(|value| (value / scale).round().clamp(-127.0, 127.0) as i8)
    .collect();
  (values, scale)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn quantize_keeps_the_largest_component_at_127() {
    let (q, s) = quantize(&[0.5, -0.25, 0.0, 0.1]);
    assert_eq!(q, vec![127, -64, 0, 25]);
    assert!((s - 0.5 / 127.0).abs() < 1e-9);
    for (value, &q) in [0.5f32, -0.25, 0.0, 0.1].iter().zip(&q) {
      assert!((value - f32::from(q) * s).abs() <= s / 2.0 + 1e-7);
    }
    assert_eq!(quantize(&[0.0, 0.0]), (vec![0, 0], 0.0));
  }
}
