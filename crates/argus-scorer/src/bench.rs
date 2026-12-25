//! The built-in synthetic benchmark (design §8.3, gate G3): Laya fp32 and int8 (with the count of
//! decisions that flip between them) and ruri, at W workers of one intra-op thread each. No post
//! is read: the texts are generated from a fixed vocabulary with the length distribution of kind 1
//! posts (character-length vigintiles of a sample of public posts).
//!
//! It loads every graph it measures, so run it with the scorer stopped (`docker compose run
//! --rm --no-deps scorer scorer --bench`): it uses the scorer container's CPU and memory caps.

use std::{path::PathBuf, sync::Arc, time::Instant};

use serde::Serialize;

use crate::{
  laya::{self, Answer, Precision},
  pool::{Job, Models, Output, Pool},
  ruri,
};

/// Character lengths of kind 1 posts at 0%, 5%, ..., 95%, 99% (a sample of public posts).
const LENGTHS: [usize; 21] = [
  0, 5, 7, 10, 12, 15, 18, 23, 29, 33, 35, 45, 61, 76, 107, 119, 140, 177, 268, 385, 953,
];

const WORDS: [&str; 40] = [
  "今日は",
  "天気",
  "が",
  "いい",
  "ですね",
  "ラーメン",
  "食べた",
  "おはよう",
  "のすたー",
  "ノード",
  "リレー",
  "検索",
  "できる",
  "ようになった",
  "草",
  "それな",
  "仕事",
  "終わった",
  "眠い",
  "猫",
  "かわいい",
  "写真",
  "を",
  "撮った",
  "、",
  "。",
  "！",
  "？",
  "nostr",
  "zap",
  "relay",
  "hello",
  "world",
  "Bitcoin",
  "⚡",
  "😀",
  "🎉",
  "#nostr",
  "https://example.com/image.jpg",
  "\n",
];

/// A small deterministic generator (xorshift64*), so every host measures the same texts.
struct Rng(u64);

impl Rng {
  fn next(&mut self) -> u64 {
    self.0 ^= self.0 >> 12;
    self.0 ^= self.0 << 25;
    self.0 ^= self.0 >> 27;
    self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
  }

  fn below(&mut self, n: usize) -> usize {
    (self.next() % n as u64) as usize
  }
}

/// `count` synthetic posts with the kind 1 length distribution.
pub fn texts(count: usize) -> Vec<String> {
  let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
  (0..count)
    .map(|_| {
      let bucket = rng.below(LENGTHS.len() - 1);
      let (low, high) = (
        LENGTHS[bucket],
        LENGTHS[bucket + 1].max(LENGTHS[bucket] + 1),
      );
      let target = low + rng.below(high - low);
      let mut text = String::new();
      while text.chars().count() < target {
        text.push_str(WORDS[rng.below(WORDS.len())]);
      }
      text.chars().take(target).collect()
    })
    .collect()
}

#[derive(Clone, Debug)]
pub struct Options {
  pub laya_dir: PathBuf,
  pub max_len: usize,
  /// ruri is measured when its directory has a graph.
  pub ruri_dir: Option<PathBuf>,
  pub ruri_size: String,
  pub posts: usize,
  pub workers: Vec<usize>,
}

#[derive(Debug, Serialize)]
pub struct Run {
  pub model: String,
  pub precision: &'static str,
  pub workers: usize,
  pub posts: usize,
  pub seconds: f64,
  pub posts_per_second: f64,
  pub load_seconds: f64,
}

#[derive(Debug, Default, Serialize)]
pub struct Flips {
  pub posts: usize,
  /// Decisions at P = 0.5 that differ between fp32 and int8 (spam and NSFW counted apart).
  pub spam: usize,
  pub nsfw: usize,
  pub max_abs_dp: f32,
  pub mean_abs_dp: f32,
}

#[derive(Debug, Serialize)]
pub struct Report {
  pub vnni: bool,
  pub available_parallelism: usize,
  pub laya_versions: Vec<String>,
  pub runs: Vec<Run>,
  pub laya_int8_flips: Option<Flips>,
  pub ruri: Option<String>,
}

fn laya_runs(
  options: &Options,
  precision: Precision,
  texts: &[String],
  runs: &mut Vec<Run>,
) -> anyhow::Result<Vec<Answer>> {
  let mut answers = Vec::new();
  for &workers in &options.workers {
    let started = Instant::now();
    let shared = laya::Shared::new(&options.laya_dir, precision, options.max_len)?;
    let mut pool = Pool::new(Some(&shared), None, workers)?;
    let load = started.elapsed();
    let jobs = |texts: &[String]| texts.iter().cloned().map(Job::Laya).collect::<Vec<_>>();
    // Warm-up: one post per worker.
    pool.run(jobs(&texts[..workers.min(texts.len())]));
    let started = Instant::now();
    let results = pool.run(jobs(texts));
    let seconds = started.elapsed().as_secs_f64();
    answers = results
      .into_iter()
      .map(|output| match output? {
        Output::Laya(answer) => Ok(answer),
        Output::Ruri(_) => Err(anyhow::anyhow!("not a Laya answer")),
      })
      .collect::<anyhow::Result<Vec<_>>>()?;
    runs.push(Run {
      model: "laya".into(),
      precision: precision.as_str(),
      workers,
      posts: texts.len(),
      seconds,
      posts_per_second: texts.len() as f64 / seconds.max(1e-9),
      load_seconds: load.as_secs_f64(),
    });
    tracing::info!(
      phase = "scorer_bench",
      model = "laya",
      precision = precision.as_str(),
      workers,
      seconds
    );
  }
  Ok(answers)
}

fn ruri_runs(
  directory: &std::path::Path,
  precision: Precision,
  texts: &[String],
  workers_list: &[usize],
  runs: &mut Vec<Run>,
) -> anyhow::Result<()> {
  let cleaned: Arc<Vec<String>> = Arc::new(
    texts
      .iter()
      .map(|text| argus_os::clean::clean(text))
      .filter(|text| !text.is_empty())
      .collect(),
  );
  for &workers in workers_list {
    let started = Instant::now();
    let mut embedders = (0..workers)
      .map(|_| ruri::Embedder::new(directory, precision))
      .collect::<anyhow::Result<Vec<_>>>()?;
    let load = started.elapsed();
    for embedder in &mut embedders {
      embedder.embed("ウォームアップ")?;
    }
    let started = Instant::now();
    let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handles: Vec<_> = embedders
      .into_iter()
      .map(|mut embedder| {
        let cleaned = Arc::clone(&cleaned);
        let next = Arc::clone(&next);
        std::thread::spawn(move || -> anyhow::Result<()> {
          loop {
            let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(text) = cleaned.get(index) else {
              return Ok(());
            };
            ruri::quantize(&embedder.embed(text)?);
          }
        })
      })
      .collect();
    for handle in handles {
      handle
        .join()
        .map_err(|_| anyhow::anyhow!("a ruri bench worker panicked"))??;
    }
    let seconds = started.elapsed().as_secs_f64();
    runs.push(Run {
      model: "ruri".into(),
      precision: precision.as_str(),
      workers,
      posts: cleaned.len(),
      seconds,
      posts_per_second: cleaned.len() as f64 / seconds.max(1e-9),
      load_seconds: load.as_secs_f64(),
    });
    tracing::info!(
      phase = "scorer_bench",
      model = "ruri",
      precision = precision.as_str(),
      workers,
      seconds
    );
  }
  Ok(())
}

pub fn run(options: &Options) -> anyhow::Result<Report> {
  let texts = texts(options.posts);
  let mut runs = Vec::new();
  let mut versions = Vec::new();
  let mut by_precision = Vec::new();
  for precision in [Precision::Fp32, Precision::Int8] {
    let graph = options.laya_dir.join(match precision {
      Precision::Fp32 => "model.onnx",
      Precision::Int8 => "model.int8.onnx",
    });
    if !graph.is_file() {
      continue;
    }
    versions.push(crate::version::laya(&graph, options.max_len, precision)?);
    by_precision.push(laya_runs(options, precision, &texts, &mut runs)?);
  }
  let flips = (by_precision.len() == 2).then(|| {
    let mut flips = Flips {
      posts: texts.len(),
      ..Flips::default()
    };
    let mut sum = 0.0;
    for (a, b) in by_precision[0].iter().zip(&by_precision[1]) {
      flips.spam += usize::from((a.spam >= 0.5) != (b.spam >= 0.5));
      flips.nsfw += usize::from((a.nsfw >= 0.5) != (b.nsfw >= 0.5));
      for delta in [(a.spam - b.spam).abs(), (a.nsfw - b.nsfw).abs()] {
        flips.max_abs_dp = flips.max_abs_dp.max(delta);
        sum += delta;
      }
    }
    flips.mean_abs_dp = sum / (2 * texts.len()).max(1) as f32;
    flips
  });
  let mut ruri_version = None;
  if let Some(directory) = &options.ruri_dir {
    for precision in [Precision::Fp32, Precision::Int8] {
      let graph = directory.join(match precision {
        Precision::Fp32 => "model.onnx",
        Precision::Int8 => "model_int8.onnx",
      });
      if graph.is_file() {
        ruri_version.get_or_insert(crate::version::ruri(&graph, &options.ruri_size, precision)?);
        ruri_runs(directory, precision, &texts, &options.workers, &mut runs)?;
      }
    }
  }
  Ok(Report {
    vnni: crate::version::vnni(),
    available_parallelism: std::thread::available_parallelism().map_or(0, usize::from),
    laya_versions: versions,
    runs,
    laya_int8_flips: flips,
    ruri: ruri_version,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn synthetic_texts_are_fixed_and_follow_the_length_table() {
    let a = texts(400);
    assert_eq!(a, texts(400));
    let lengths: Vec<usize> = a.iter().map(|text| text.chars().count()).collect();
    assert!(lengths.contains(&0) || lengths.iter().min() < Some(&5));
    assert!(lengths.iter().any(|&n| n > 385));
    assert!(lengths.iter().all(|&n| n <= 953));
  }
}
