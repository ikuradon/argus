use std::time::{Duration, Instant};

use argus_nostr::{Event, IdForm, JsonInputError, VerificationError};
use argus_proto::{
  Annotations, FUTURE_TOLERANCE_SECONDS, Judged, Rejection, SourcedEvent, Verdict,
};
use argus_rules::{Denylist, VANISH_KIND, is_indexed_kind};
use secp256k1::{Secp256k1, VerifyOnly};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub enum Decision {
  Accept,
  Annotate(Annotations),
  Verified(IdForm),
  Reject(Rejection),
}

pub trait Judge: Send + Sync {
  fn name(&self) -> &'static str;
  /// Change the version when code, thresholds, or configuration change the decision.
  fn version(&self) -> u64;
  /// Only the judges that return true run for deletion requests (kind 5) and requests to vanish
  /// (kind 62): authenticity and time.
  /// The size policy and the content policies do not, so every readable deletion is honored; the
  /// only size limit of a kind 5 event is the pipeline's absolute input limit.
  fn checks_deletions(&self) -> bool {
    false
  }
  fn judge(&self, input: &SourcedEvent, now: u64) -> Decision;
}

pub trait Observer {
  fn verified(&self, _form: IdForm) {}
  fn judged(&self, _judge: &'static str, _elapsed: Duration) {}
}

impl Observer for () {}

pub struct Pipeline {
  absolute_input_bytes: usize,
  judges: Vec<Box<dyn Judge>>,
  version: u64,
}

impl Pipeline {
  pub fn standard(absolute_input_bytes: usize, limits: SizeLimits, denylist: Denylist) -> Self {
    Self::new(
      absolute_input_bytes,
      vec![
        Box::new(Authenticity(Secp256k1::verification_only())),
        Box::new(Future),
        Box::new(Size(limits)),
        Box::new(Kind),
        Box::new(Denied::new(denylist)),
      ],
    )
  }

  fn new(absolute_input_bytes: usize, judges: Vec<Box<dyn Judge>>) -> Self {
    let mut hash = Sha256::new();
    hash.update(b"argus-minos-v1");
    for judge in &judges {
      let name = judge.name().as_bytes();
      hash.update((name.len() as u64).to_be_bytes());
      hash.update(name);
      hash.update(judge.version().to_be_bytes());
      hash.update([u8::from(judge.checks_deletions())]);
    }
    Self {
      absolute_input_bytes,
      judges,
      version: truncate(hash),
    }
  }

  pub fn version(&self) -> u64 {
    self.version
  }

  pub fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
    self.judges.iter().map(|judge| judge.name())
  }

  pub fn with_judge(mut self, judge: impl Judge + 'static) -> Self {
    self.judges.push(Box::new(judge));
    Self::new(self.absolute_input_bytes, self.judges)
  }

  /// An absolute-limit error leaves the input unauthenticated. Only successful
  /// results can be sent to the journal planner.
  pub fn evaluate(
    &self,
    sourced: SourcedEvent,
    now: u64,
    observer: &impl Observer,
  ) -> Result<Judged, JsonInputError> {
    if !fits_json_budget(&sourced.event, self.absolute_input_bytes) {
      return Err(JsonInputError::TooLarge);
    }
    let mut output = Judged {
      sourced,
      verdict: Verdict::Accept,
      annotations: Annotations::new(),
      judge_version: self.version,
    };
    for judge in &self.judges {
      if matches!(output.sourced.event.kind, 5 | VANISH_KIND) && !judge.checks_deletions() {
        continue;
      }
      let started = Instant::now();
      let decision = judge.judge(&output.sourced, now);
      observer.judged(judge.name(), started.elapsed());
      match decision {
        Decision::Accept => (),
        Decision::Verified(form) => observer.verified(form),
        Decision::Annotate(values) => output.annotations.extend(values),
        Decision::Reject(reason) => {
          output.verdict = Verdict::Reject {
            reason,
            judge: argus_nostr::Sensitive::new(judge.name().into()),
            version: judge.version(),
          };
          break;
        }
      }
    }
    Ok(output)
  }
}

fn truncate(hash: Sha256) -> u64 {
  u64::from_be_bytes(hash.finalize()[..8].try_into().expect("eight bytes"))
}

struct Authenticity(Secp256k1<VerifyOnly>);

impl Judge for Authenticity {
  fn name(&self) -> &'static str {
    "authenticity"
  }
  fn version(&self) -> u64 {
    1
  }
  fn checks_deletions(&self) -> bool {
    true
  }
  fn judge(&self, input: &SourcedEvent, _: u64) -> Decision {
    match input.event.verify(&self.0) {
      Ok(form) => Decision::Verified(form),
      Err(VerificationError::Id) => Decision::Reject(Rejection::Id),
      Err(VerificationError::Signature) => Decision::Reject(Rejection::Signature),
    }
  }
}

struct Future;

impl Judge for Future {
  fn name(&self) -> &'static str {
    "future"
  }
  fn version(&self) -> u64 {
    1
  }
  fn checks_deletions(&self) -> bool {
    true
  }
  fn judge(&self, input: &SourcedEvent, now: u64) -> Decision {
    reject_if(
      input.event.created_at > now.saturating_add(FUTURE_TOLERANCE_SECONDS),
      Rejection::Future,
    )
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SizeLimits {
  pub content_bytes: usize,
  pub tags: usize,
  pub event_bytes: usize,
  /// The whole-event limit of a follow list (kind 3) in place of `event_bytes` and `tags`: its
  /// `p` tags make it the one kind whose ordinary events exceed them. The pipeline's
  /// `absolute_input_bytes` still bounds it.
  pub kind3_event_bytes: usize,
}

impl Default for SizeLimits {
  fn default() -> Self {
    Self {
      content_bytes: 64 * 1024,
      tags: 2_000,
      event_bytes: 256 * 1024,
      kind3_event_bytes: 1024 * 1024,
    }
  }
}

struct Size(SizeLimits);

impl Judge for Size {
  fn name(&self) -> &'static str {
    "size"
  }
  fn version(&self) -> u64 {
    let mut hash = Sha256::new();
    hash.update(b"argus-minos-size-v2");
    for limit in [
      self.0.content_bytes,
      self.0.tags,
      self.0.event_bytes,
      self.0.kind3_event_bytes,
    ] {
      hash.update((limit as u64).to_be_bytes());
    }
    truncate(hash)
  }
  fn judge(&self, input: &SourcedEvent, _: u64) -> Decision {
    let event = &input.event;
    let (tags, bytes) = if event.kind == 3 {
      (usize::MAX, self.0.kind3_event_bytes)
    } else {
      (self.0.tags, self.0.event_bytes)
    };
    reject_if(
      event.content.expose().len() > self.0.content_bytes
        || event.tags.len() > tags
        || !fits_json_budget(event, bytes),
      Rejection::Size,
    )
  }
}

fn fits_json_budget(event: &Event, bytes: usize) -> bool {
  event.content.expose().len() <= bytes && serde_json::to_writer(SizeBudget(bytes), event).is_ok()
}

struct SizeBudget(usize);

impl std::io::Write for SizeBudget {
  fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
    self.0 = self
      .0
      .checked_sub(bytes.len())
      .ok_or_else(|| std::io::Error::other("event size limit"))?;
    Ok(bytes.len())
  }

  fn flush(&mut self) -> std::io::Result<()> {
    Ok(())
  }
}

struct Kind;

impl Judge for Kind {
  fn name(&self) -> &'static str {
    "kind"
  }
  fn version(&self) -> u64 {
    1
  }
  fn judge(&self, input: &SourcedEvent, _: u64) -> Decision {
    reject_if(!is_indexed_kind(input.event.kind), Rejection::Kind)
  }
}

struct Denied {
  list: Denylist,
  version: u64,
}

impl Denied {
  fn new(list: Denylist) -> Self {
    let mut hash = Sha256::new();
    hash.update(b"argus-minos-denied-v1");
    for key in list.keys() {
      hash.update(key.as_bytes());
    }
    Self {
      list,
      version: truncate(hash),
    }
  }
}

impl Judge for Denied {
  fn name(&self) -> &'static str {
    "denied"
  }
  fn version(&self) -> u64 {
    self.version
  }
  fn judge(&self, input: &SourcedEvent, _: u64) -> Decision {
    reject_if(self.list.denies(&input.event), Rejection::Denied)
  }
}

fn reject_if(condition: bool, reason: Rejection) -> Decision {
  if condition {
    Decision::Reject(reason)
  } else {
    Decision::Accept
  }
}
