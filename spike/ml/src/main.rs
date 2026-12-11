use ort::{session::Session, value::Tensor};
use serde::{Deserialize, Serialize};
use std::{env, error::Error, fs::File, io::BufWriter};
use tokenizers::{Tokenizer, TruncationParams};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Deserialize)]
struct Input {
  ids: Vec<String>,
  texts: Vec<String>,
}

#[derive(Serialize)]
struct Output {
  ids: Vec<String>,
  tokens: Vec<Vec<u32>>,
  vectors: Vec<Vec<f32>>,
  threads: usize,
}

fn main() -> Result<()> {
  let args: Vec<_> = env::args().skip(1).collect();
  let [library, graph, tokenizer, sample, threads, output] = args.as_slice() else {
    return Err("usage: argus-ort-parity ORT_SO GRAPH TOKENIZER SAMPLE THREADS OUTPUT".into());
  };
  let threads: usize = threads.parse()?;
  ort::init_from(library)?.commit();
  let mut session = Session::builder()?
    .with_intra_threads(threads)
    .map_err(|err| err.to_string())?
    .with_inter_threads(1)
    .map_err(|err| err.to_string())?
    .with_intra_op_spinning(false)
    .map_err(|err| err.to_string())?
    .with_memory_pattern(false)
    .map_err(|err| err.to_string())?
    .commit_from_file(graph)?;
  let mut tokenizer = Tokenizer::from_file(tokenizer)?;
  tokenizer.with_padding(None);
  tokenizer.with_truncation(Some(TruncationParams {
    max_length: 128,
    ..Default::default()
  }))?;
  let padding = tokenizer.token_to_id("<pad>").ok_or("missing <pad>")? as i64;
  let input: Input = serde_json::from_reader(File::open(sample)?)?;
  let tokens: Vec<_> = tokenizer
    .encode_batch(input.texts, true)?
    .into_iter()
    .map(|token| token.get_ids().to_vec())
    .collect();
  let mut order: Vec<_> = (0..tokens.len()).collect();
  order.sort_by_key(|&row| tokens[row].len());
  let mut vectors = vec![Vec::new(); tokens.len()];
  for rows in order.chunks(32) {
    let width = rows.iter().map(|&row| tokens[row].len()).max().unwrap();
    let mut ids = vec![padding; rows.len() * width];
    let mut mask = vec![0i64; rows.len() * width];
    for (batch_row, &row) in rows.iter().enumerate() {
      let start = batch_row * width;
      let end = start + tokens[row].len();
      for (target, &id) in ids[start..end].iter_mut().zip(&tokens[row]) {
        *target = id.into();
      }
      mask[start..end].fill(1);
    }
    let shape = [rows.len(), width];
    let outputs = session.run(ort::inputs![
        "input_ids" => Tensor::from_array((shape, ids))?,
        "attention_mask" => Tensor::from_array((shape, mask))?,
    ])?;
    let (hidden_shape, hidden) = outputs["last_hidden_state"].try_extract_tensor::<f32>()?;
    let dimensions = hidden_shape[2] as usize;
    for (batch_row, &row) in rows.iter().enumerate() {
      let start = batch_row * width * dimensions;
      let end = start + tokens[row].len() * dimensions;
      let mut pooled = vec![0.0; dimensions];
      for token in hidden[start..end].chunks_exact(dimensions) {
        for (value, &element) in pooled.iter_mut().zip(token) {
          *value += element;
        }
      }
      let inverse_length = 1.0 / tokens[row].len() as f32;
      for value in &mut pooled {
        *value *= inverse_length;
      }
      let norm = pooled.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-12);
      for value in &mut pooled {
        *value /= norm;
      }
      vectors[row] = pooled;
    }
  }
  serde_json::to_writer(
    BufWriter::new(File::create(output)?),
    &Output {
      ids: input.ids,
      tokens,
      vectors,
      threads,
    },
  )?;
  Ok(())
}
