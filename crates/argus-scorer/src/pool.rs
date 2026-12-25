//! The inference workers: each holds one Laya session and one ruri session (`Session::run` takes
//! `&mut`), of one intra-op thread each, sharing the encoders and the prepacked weights.

use std::{
  panic::{AssertUnwindSafe, catch_unwind},
  thread::JoinHandle,
  time::Duration,
};

use anyhow::anyhow;
use crossbeam_channel::{Receiver, Sender, unbounded};

use crate::{laya, ruri};

/// One model input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Job {
  /// Laya on the raw text of a post.
  Laya(String),
  /// ruri on the cleaned text of a post or the text of a profile (never empty).
  Ruri(String),
}

/// What a job gives.
#[derive(Clone, Debug, PartialEq)]
pub enum Output {
  Laya(laya::Answer),
  /// The normalized embedding.
  Ruri(Vec<f32>),
}

/// Runs jobs. A trait so the lanes run with fake models in tests.
pub trait Models {
  /// One output per job, in order.
  fn run(&mut self, jobs: Vec<Job>) -> Vec<anyhow::Result<Output>>;
}

/// The longest wait for one answer. A worker past it is stuck inside the runtime and cannot be
/// stopped: the process exits, and the container restarts.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(300);

type Done = (usize, anyhow::Result<Output>);

pub struct Pool {
  jobs: Option<Sender<(usize, Job)>>,
  done: Receiver<Done>,
  workers: Vec<JoinHandle<()>>,
}

impl Pool {
  /// `workers` workers with a session of each given model, all loaded before this returns.
  pub fn new(
    laya: Option<&laya::Shared>,
    ruri: Option<&ruri::Shared>,
    workers: usize,
  ) -> anyhow::Result<Self> {
    let (jobs, queue) = unbounded::<(usize, Job)>();
    let (results, done) = unbounded::<Done>();
    let mut handles = Vec::with_capacity(workers);
    for n in 0..workers {
      let mut laya = laya.map(laya::Shared::model).transpose()?;
      let mut ruri = ruri.map(ruri::Shared::embedder).transpose()?;
      let queue = queue.clone();
      let results = results.clone();
      handles.push(
        std::thread::Builder::new()
          .name(format!("scorer-{n}"))
          .spawn(move || {
            for (index, job) in queue {
              // A panic on one text is that text's error, not a lost answer.
              let output = catch_unwind(AssertUnwindSafe(|| match &job {
                Job::Laya(text) => laya
                  .as_mut()
                  .ok_or_else(|| anyhow!("Laya is not enabled"))?
                  .answer(text)
                  .map(Output::Laya),
                Job::Ruri(text) => ruri
                  .as_mut()
                  .ok_or_else(|| anyhow!("ruri is not enabled"))?
                  .embed(text)
                  .map(Output::Ruri),
              }))
              .unwrap_or_else(|_| Err(anyhow!("a scorer worker panicked")));
              if results.send((index, output)).is_err() {
                break;
              }
            }
          })?,
      );
    }
    Ok(Self {
      jobs: Some(jobs),
      done,
      workers: handles,
    })
  }
}

impl Models for Pool {
  fn run(&mut self, jobs: Vec<Job>) -> Vec<anyhow::Result<Output>> {
    let count = jobs.len();
    let mut out: Vec<Option<anyhow::Result<Output>>> = (0..count).map(|_| None).collect();
    let sender = self.jobs.as_ref().expect("open until drop");
    for (index, job) in jobs.into_iter().enumerate() {
      if sender.send((index, job)).is_err() {
        break;
      }
    }
    for _ in 0..count {
      match self.done.recv_timeout(ANSWER_TIMEOUT) {
        Ok((index, result)) => out[index] = Some(result),
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
          tracing::error!(
            phase = "scorer_worker_stuck",
            seconds = ANSWER_TIMEOUT.as_secs()
          );
          std::process::exit(70);
        }
        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
      }
    }
    out
      .into_iter()
      .map(|result| result.unwrap_or_else(|| Err(anyhow!("a scorer worker stopped"))))
      .collect()
  }
}

impl Drop for Pool {
  fn drop(&mut self) {
    self.jobs.take();
    for worker in self.workers.drain(..) {
      let _ = worker.join();
    }
  }
}
