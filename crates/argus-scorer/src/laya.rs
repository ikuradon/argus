//! Laya (spam and NSFW), a Rust port of the official `laya` ONNX runtime for the two `noul`
//! questions the scorer asks (design §5.2, §11 Q8).
//!
//! The port covers exactly what the scorer uses: a JSON state `{"post": text}`, two `noul`
//! questions with the default options, no option order, no calibration map, no language
//! temperature. It follows `laya/common.py` (`build_head`, `build_sequence`, `serialize_state`)
//! and `laya/onnx_agent.py` (`_collate_items_numpy`, `_decode_answers`) of laya 0.6.0; the parity
//! test (`tools/laya-parity/`) compares it with that package on real posts.

use std::{
  path::{Path, PathBuf},
  sync::Arc,
};

use anyhow::{Context, anyhow, bail};
use ort::{
  session::{Session, builder::PrepackedWeights},
  value::Tensor,
};
use serde::Deserialize;
use tokenizers::Tokenizer;

/// The checkpoint the ONNX graphs were exported from (Hugging Face revision of
/// `convaiinnovations/laya`, multilingual). Its first 8 characters go into the version.
pub const CHECKPOINT_REVISION: &str = "ed6524f5ce8961e6b8dbd25004fa9b8ac8e80ec5";

/// The two questions. Changing a word changes the answers, so it needs a new
/// [`QUESTIONS_REVISION`] (and with it a new version: the backlog lane re-scores).
pub const QUESTION_SPAM: &str =
  "Is `post` spam, advertising, a scam or a follow-for-follow request?";
pub const QUESTION_NSFW: &str =
  "Is `post` sexual or adult (18+) content, or an advertisement for it?";
pub const QUESTIONS_REVISION: &str = "q1";
/// The official package's temperature bounds (`laya/common.py` `clamp_temperature`).
const TEMPERATURE_MIN: f32 = 0.5;
const TEMPERATURE_MAX: f32 = 5.0;

/// The option texts of a `noul` question without criteria or labels (`render_options`), in
/// semantic order: false, then true.
const NOUL_OPTIONS: [&str; 2] = [
  "false: no, the statement does not hold",
  "true: yes, the statement holds",
];

/// `QTYPES["noul"]` of the exported graph.
const QTYPE_NOUL: i64 = 2;
/// The option tokens are cut here (`build_head`).
const OPTION_TOKENS: usize = 48;

/// The configured graph.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Precision {
  #[default]
  Fp32,
  Int8,
}

impl Precision {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Fp32 => "fp32",
      Self::Int8 => "int8",
    }
  }

  fn graph(self) -> &'static str {
    match self {
      Self::Fp32 => "model.onnx",
      Self::Int8 => "model.int8.onnx",
    }
  }
}

/// `rl_agent_config.json`: the lengths and temperatures the checkpoint was exported with.
#[derive(Deserialize)]
struct AgentConfig {
  head_max_len: usize,
  temperature: Vec<f32>,
  #[serde(default)]
  temperature_by_options: std::collections::BTreeMap<String, f32>,
}

/// One question's head: `[CLS] noul question: ... [SEP] [MASK] opt0 [MASK] opt1 [SEP]` and the
/// positions of its two `[MASK]` markers.
#[derive(Clone, Debug)]
struct Head {
  ids: Vec<u32>,
  markers: Vec<usize>,
}

/// The input builder: tokenizer and the two precomputed heads.
pub struct Encoder {
  tokenizer: Tokenizer,
  heads: [Head; 2],
  sep: u32,
  pad: u32,
  max_len: usize,
  temperature: f32,
}

/// The rows of one post, one per question.
#[derive(Clone, Debug, PartialEq)]
pub struct Rows {
  pub ids: [Vec<u32>; 2],
  pub markers: [Vec<usize>; 2],
}

impl Encoder {
  /// `directory` holds `tokenizer/tokenizer.json` and `rl_agent_config.json`.
  pub fn new(directory: &Path, max_len: usize) -> anyhow::Result<Self> {
    let config: AgentConfig = serde_json::from_slice(
      &std::fs::read(directory.join("rl_agent_config.json"))
        .context("cannot read the Laya rl_agent_config.json")?,
    )
    .context("invalid Laya rl_agent_config.json")?;
    let mut tokenizer = Tokenizer::from_file(directory.join("tokenizer").join("tokenizer.json"))
      .map_err(|error| anyhow!("cannot load the Laya tokenizer: {error}"))?;
    tokenizer.with_padding(None);
    tokenizer
      .with_truncation(None)
      .map_err(|error| anyhow!("cannot configure the Laya tokenizer: {error}"))?;
    let token = |text: &str| {
      tokenizer
        .token_to_id(text)
        .ok_or_else(|| anyhow!("the Laya tokenizer has no {text}"))
    };
    // tokenizer_config.json: cls = bos, sep = eos.
    let (cls, sep, mask, pad) = (
      token("<bos>")?,
      token("<eos>")?,
      token("<mask>")?,
      token("<pad>")?,
    );
    // `temperature[QTYPES[noul]]` unless `temperature_by_options` has the 2-option bucket.
    let temperature = config
      .temperature_by_options
      .get("noul:2")
      .copied()
      .or_else(|| config.temperature.get(QTYPE_NOUL as usize).copied())
      .ok_or_else(|| anyhow!("rl_agent_config.json has no noul temperature"))?;
    if !temperature.is_finite() {
      bail!("rl_agent_config.json has an invalid noul temperature");
    }
    // As the official package (`clamp_temperature`).
    let temperature = temperature.clamp(TEMPERATURE_MIN, TEMPERATURE_MAX);
    let mut encoder = Self {
      tokenizer,
      heads: [
        Head {
          ids: Vec::new(),
          markers: Vec::new(),
        },
        Head {
          ids: Vec::new(),
          markers: Vec::new(),
        },
      ],
      sep,
      pad,
      max_len,
      temperature,
    };
    let heads = [QUESTION_SPAM, QUESTION_NSFW]
      .map(|question| encoder.head(question, config.head_max_len, cls, mask));
    let [spam, nsfw] = heads;
    encoder.heads = [spam?, nsfw?];
    if encoder
      .heads
      .iter()
      .any(|head| head.ids.len() >= max_len || head.markers.len() != 2)
    {
      bail!("the Laya question heads do not fit max_len {max_len}");
    }
    Ok(encoder)
  }

  fn tokens(&self, text: &str) -> anyhow::Result<Vec<u32>> {
    Ok(
      self
        .tokenizer
        .encode(text, false)
        .map_err(|error| anyhow!("Laya tokenizer: {error}"))?
        .get_ids()
        .to_vec(),
    )
  }

  /// `build_head` for a `noul` question without criteria, labels or option order.
  fn head(&self, question: &str, head_max_len: usize, cls: u32, mask: u32) -> anyhow::Result<Head> {
    let question = question.replace("<mask>", " ");
    let mut head_ids = self.tokens(&format!("noul question: {question}"))?;
    let mut options = Vec::new();
    for option in NOUL_OPTIONS {
      let mut tokens = self.tokens(&format!(" {}", option.replace("<mask>", " ")))?;
      tokens.truncate(OPTION_TOKENS);
      let mut ids = vec![mask];
      ids.extend(tokens);
      options.push(ids);
    }
    let used = |options: &[Vec<u32>]| options.iter().map(Vec::len).sum::<usize>();
    let mut budget = head_max_len as isize - used(&options) as isize;
    if budget < 16 {
      let per = 4.max((head_max_len.saturating_sub(16)) / options.len().max(1));
      for option in &mut options {
        option.truncate(per);
      }
      budget = head_max_len as isize - used(&options) as isize;
    }
    head_ids.truncate(budget.max(8) as usize);
    let mut ids = vec![cls];
    ids.extend(head_ids);
    ids.push(self.sep);
    let mut markers = Vec::new();
    for option in options {
      markers.push(ids.len());
      ids.extend(option);
    }
    ids.push(self.sep);
    Ok(Head { ids, markers })
  }

  /// The state's tokens: `json.dumps({"post": text}, ensure_ascii=False)` with `<mask>` blanked.
  pub fn state_tokens(&self, text: &str) -> anyhow::Result<Vec<u32>> {
    self.tokens(&state_text(text).replace("<mask>", " "))
  }

  /// `build_sequence` for both questions (the state tokenized once, as `_encode_state` does).
  pub fn rows(&self, text: &str) -> anyhow::Result<Rows> {
    let state = self.state_tokens(text)?;
    let row = |head: &Head| {
      let room = self.max_len.saturating_sub(head.ids.len() + 1);
      let mut ids = head.ids.clone();
      ids.extend_from_slice(&state[..state.len().min(room)]);
      ids.push(self.sep);
      ids.truncate(self.max_len);
      let markers = head
        .markers
        .iter()
        .copied()
        .filter(|&marker| marker < self.max_len)
        .collect();
      (ids, markers)
    };
    let (spam_ids, spam_markers) = row(&self.heads[0]);
    let (nsfw_ids, nsfw_markers) = row(&self.heads[1]);
    Ok(Rows {
      ids: [spam_ids, nsfw_ids],
      markers: [spam_markers, nsfw_markers],
    })
  }
}

/// `serialize_state({"post": text})`: Python's `json.dumps` with `ensure_ascii=False` and the
/// default separators. Its escapes equal serde_json's: `"`, `\`, `\b \f \n \r \t`, other controls
/// as `\u00xx` (lower-case hex), nothing else.
pub fn state_text(text: &str) -> String {
  let quoted = serde_json::to_string(text).expect("a string serializes");
  format!("{{\"post\": {quoted}}}")
}

/// The answer of one post: P(true) of each question.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Answer {
  pub spam: f32,
  pub nsfw: f32,
}

impl Answer {
  /// The stored score: P × 100, rounded, 0–100.
  pub fn percent(probability: f32) -> u8 {
    (probability.clamp(0.0, 1.0) * 100.0).round() as u8
  }
}

/// A loaded graph and its input builder, used by one worker at a time (`Session::run` takes
/// `&mut`). Workers share the encoder and the prepacked weights.
pub struct Model {
  session: Session,
  encoder: Arc<Encoder>,
}

/// What every worker of one graph shares.
#[derive(Clone)]
pub struct Shared {
  pub directory: PathBuf,
  pub precision: Precision,
  pub encoder: Arc<Encoder>,
  prepacked: PrepackedWeights,
}

impl Shared {
  pub fn new(directory: &Path, precision: Precision, max_len: usize) -> anyhow::Result<Self> {
    Ok(Self {
      directory: directory.to_owned(),
      precision,
      encoder: Arc::new(Encoder::new(directory, max_len)?),
      prepacked: PrepackedWeights::new(),
    })
  }

  pub fn graph(&self) -> PathBuf {
    self.directory.join(self.precision.graph())
  }

  /// One session for one worker, one intra-op thread (design §8.3: 1 thread per worker).
  pub fn model(&self) -> anyhow::Result<Model> {
    let session = crate::onnx_session(&self.graph(), Some(&self.prepacked))?;
    Ok(Model {
      session,
      encoder: Arc::clone(&self.encoder),
    })
  }
}

impl Model {
  /// Both questions of one post in one run (`_collate_items_numpy`, then `_decode_answers`).
  pub fn answer(&mut self, text: &str) -> anyhow::Result<Answer> {
    let rows = self.encoder.rows(text)?;
    let width = rows.ids.iter().map(Vec::len).max().unwrap_or(0);
    let columns = rows.markers.iter().map(Vec::len).max().unwrap_or(0).max(2);
    let mut ids = vec![i64::from(self.encoder.pad); 2 * width];
    let mut attention = vec![0i64; 2 * width];
    let mut positions = vec![0i64; 2 * columns];
    let mut present = vec![false; 2 * columns];
    for row in 0..2 {
      for (column, &id) in rows.ids[row].iter().enumerate() {
        ids[row * width + column] = i64::from(id);
        attention[row * width + column] = 1;
      }
      for (column, &marker) in rows.markers[row].iter().enumerate() {
        positions[row * columns + column] = marker as i64;
        present[row * columns + column] = true;
      }
    }
    let outputs = self
      .session
      .run(ort::inputs![
        "input_ids" => Tensor::from_array(([2, width], ids))?,
        "attention_mask" => Tensor::from_array(([2, width], attention))?,
        "marker_pos" => Tensor::from_array(([2, columns], positions))?,
        "marker_mask" => Tensor::from_array(([2, columns], present))?,
        "qtype" => Tensor::from_array(([2], vec![QTYPE_NOUL; 2]))?,
      ])
      .map_err(|error| anyhow!("Laya inference: {error}"))?;
    let (shape, logits) = outputs["logits"]
      .try_extract_tensor::<f32>()
      .map_err(|error| anyhow!("Laya logits: {error}"))?;
    let stride = usize::try_from(*shape.last().unwrap_or(&0)).unwrap_or(0);
    if shape.len() != 2 || shape[0] != 2 || stride < 2 {
      bail!("unexpected Laya logits shape");
    }
    let temperature = self.encoder.temperature;
    let probability = |row: usize| {
      let k = rows.markers[row].len();
      let z: Vec<f32> = logits[row * stride..row * stride + k]
        .iter()
        .map(|logit| logit / temperature)
        .collect();
      let top = z.iter().copied().fold(f32::NEG_INFINITY, f32::max);
      let exp: Vec<f32> = z.iter().map(|value| (value - top).exp()).collect();
      exp[1] / exp.iter().sum::<f32>()
    };
    let answer = Answer {
      spam: probability(0),
      nsfw: probability(1),
    };
    // A broken graph or weights file: an error (counted, the post stays unscored), never a 0.
    if !(answer.spam.is_finite() && answer.nsfw.is_finite()) {
      bail!("Laya gave a non-finite probability");
    }
    Ok(answer)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_state_is_python_json_with_its_separators() {
    assert_eq!(state_text(""), r#"{"post": ""}"#);
    assert_eq!(
      state_text("a\"b\\c\nd\u{1}é😀\u{7f}"),
      "{\"post\": \"a\\\"b\\\\c\\nd\\u0001é😀\u{7f}\"}"
    );
  }

  #[test]
  fn percent_rounds_and_clamps() {
    assert_eq!(Answer::percent(0.004), 0);
    assert_eq!(Answer::percent(0.005), 1);
    assert_eq!(Answer::percent(0.999), 100);
    assert_eq!(Answer::percent(1.5), 100);
    assert_eq!(Answer::percent(f32::NAN), 0);
  }
}
