use serde::{Deserialize, Serialize};
use std::{env, error::Error, io, time::Instant};
use usearch::{Index, IndexOptions, MetricKind, ScalarKind};

#[derive(Deserialize)]
struct Input {
  queries: Vec<Vec<f32>>,
  eligible: Vec<bool>,
  expansion_search: usize,
}

#[derive(Serialize)]
struct Query {
  latency_ms: f64,
  keys: Vec<u64>,
  row: usize,
}

fn main() -> Result<(), Box<dyn Error>> {
  let mut args = env::args().skip(1);
  let path = args.next().ok_or("missing mmap index path")?;
  let precision = args.next().ok_or("missing vector precision")?;
  let input: Input = serde_json::from_reader(io::stdin().lock())?;
  let dimensions = input.queries.first().ok_or("no queries")?.len();
  let index = Index::new(&IndexOptions {
    dimensions,
    metric: MetricKind::Cos,
    quantization: match precision.as_str() {
      "i8" => ScalarKind::I8,
      "f16" => ScalarKind::F16,
      _ => return Err("unsupported vector precision".into()),
    },
    expansion_search: input.expansion_search,
    ..Default::default()
  })?;
  index.view(&path)?;
  index.change_expansion_search(input.expansion_search);
  let eligible = |id: u64| input.eligible.get(id as usize).copied().unwrap_or(false);
  for vector in &input.queries {
    index.filtered_search(vector, 100, eligible)?;
  }
  let mut results = Vec::with_capacity(input.queries.len() * 3);
  for _ in 0..3 {
    for (row, vector) in input.queries.iter().enumerate() {
      let started = Instant::now();
      let found = index.filtered_search(vector, 100, eligible)?;
      results.push(Query {
        latency_ms: started.elapsed().as_secs_f64() * 1000.0,
        keys: found.keys,
        row,
      });
    }
  }
  serde_json::to_writer(io::stdout().lock(), &results)?;
  Ok(())
}
