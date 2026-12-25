//! The Rust half of the Laya parity test (`tools/laya-parity/run.sh`): reads `{"text": ...}`
//! lines, writes `{"ids": [[..], [..]], "spam": p, "nsfw": p}` lines in the same order.
//!
//! Usage: laya_parity MODEL_DIR fp32|int8 MAX_LEN INPUT OUTPUT

use std::{
  fs::File,
  io::{BufRead, BufReader, BufWriter, Write},
  path::Path,
};

use argus_scorer::laya::{Precision, Shared};

fn main() -> anyhow::Result<()> {
  let args: Vec<String> = std::env::args().skip(1).collect();
  let [directory, precision, max_len, input, output] = args.as_slice() else {
    anyhow::bail!("usage: laya_parity MODEL_DIR fp32|int8 MAX_LEN INPUT OUTPUT");
  };
  let precision = match precision.as_str() {
    "fp32" => Precision::Fp32,
    "int8" => Precision::Int8,
    _ => anyhow::bail!("precision is fp32 or int8"),
  };
  let shared = Shared::new(Path::new(directory), precision, max_len.parse()?)?;
  let mut model = shared.model()?;
  let mut out = BufWriter::new(File::create(output)?);
  for line in BufReader::new(File::open(input)?).lines() {
    let value: serde_json::Value = serde_json::from_str(&line?)?;
    let text = value["text"].as_str().unwrap_or_default();
    let rows = shared.encoder.rows(text)?;
    let answer = model.answer(text)?;
    serde_json::to_writer(
      &mut out,
      &serde_json::json!({"ids": rows.ids, "spam": answer.spam, "nsfw": answer.nsfw}),
    )?;
    out.write_all(b"\n")?;
  }
  out.flush()?;
  Ok(())
}
