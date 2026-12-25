//! Requests to vanish (NIP-62) on the writer's side: which ones reach Argus, and the dry run.
//!
//! Counts only, in the log and the metrics: never a pubkey, an ID or a reason text.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use argus_nostr::{EventId, Pubkey};
use argus_obs::{Config, Metrics, VanishMode, VanishReach, VanishScope, shutdown};
use argus_panoptes::Writer;
use argus_proto::{Judged, SourceId, Verdict};

const REJECTED: &str = "rejected";

pub(crate) struct Requests {
  mode: VanishMode,
  scope: VanishScope,
  /// Every request seen since the start, once however many sources and reads brought it.
  seen: BTreeSet<EventId>,
  rejected: BTreeSet<EventId>,
  counts: BTreeMap<&'static str, u64>,
  /// The honoured ones: author -> up to when.
  honoured: BTreeMap<Pubkey, u64>,
  reported: Option<(BTreeMap<&'static str, u64>, argus_panoptes::VanishPlan)>,
}

impl Requests {
  pub fn new(config: &Config) -> Self {
    Self {
      mode: config.vanish.mode,
      scope: config.vanish_scope(),
      seen: BTreeSet::new(),
      rejected: BTreeSet::new(),
      counts: BTreeMap::new(),
      honoured: BTreeMap::new(),
      reported: None,
    }
  }

  /// The clock of the alert starts with ingest, so a source that is never read is noticed too.
  pub fn watch(&self, sources: &[SourceId], now: u64, metrics: &Metrics) {
    if self.mode != VanishMode::Off {
      for source in sources {
        metrics
          .ingest_vanish_last_read_timestamp_seconds
          .with_label_values(&[source.expose()])
          .set(now as i64);
      }
    }
  }

  /// Take in judged requests. Returns what the writer is to record: nothing unless `mode` is
  /// `apply`.
  pub fn honoured(
    &mut self,
    judged: impl IntoIterator<Item = Judged>,
    metrics: &Metrics,
  ) -> BTreeMap<Pubkey, u64> {
    let mut honoured = BTreeMap::new();
    for judged in judged {
      let event = &judged.sourced.event;
      // A copy that failed the check says nothing about the event of that ID.
      let label = if judged.verdict == Verdict::Accept {
        if !self.seen.insert(event.id) {
          continue;
        }
        let reach = self.scope.reach(event);
        if reach != VanishReach::Other {
          for map in [&mut honoured, &mut self.honoured] {
            let at = map.entry(event.pubkey).or_insert(0);
            *at = (*at).max(event.created_at);
          }
        }
        reach.label()
      } else {
        if !self.rejected.insert(event.id) {
          continue;
        }
        REJECTED
      };
      *self.counts.entry(label).or_default() += 1;
      metrics
        .ingest_vanish_requests
        .with_label_values(&[label])
        .set(self.counts[label] as i64);
    }
    if self.mode == VanishMode::Apply {
      honoured
    } else {
      BTreeMap::new()
    }
  }

  /// Every request `source` holds was read: count what the honoured ones cover in the store now.
  /// In `dry_run` this is what `apply` would remove.
  pub fn read(
    &mut self,
    source: &SourceId,
    writer: &Writer,
    now: u64,
    metrics: &Metrics,
  ) -> Result<()> {
    let Some(plan) = writer.vanish_plan(&self.honoured, &shutdown::requested)? else {
      return Ok(());
    };
    metrics.ingest_vanish_pending_events.set(plan.events as i64);
    metrics
      .ingest_vanish_last_read_timestamp_seconds
      .with_label_values(&[source.expose()])
      .set(now as i64);
    let report = (self.counts.clone(), plan);
    if self.reported.as_ref() == Some(&report) {
      return Ok(());
    }
    let count = |label: &str| self.counts.get(label).copied().unwrap_or(0);
    tracing::info!(
      phase = if self.mode == VanishMode::Apply {
        "vanish_read"
      } else {
        "vanish_dry_run"
      },
      source = source.expose(),
      requests_all_relays = count("all_relays"),
      requests_own = count("own"),
      requests_source = count("source"),
      requests_other = count("other"),
      requests_rejected = count(REJECTED),
      authors_honoured = self.honoured.len(),
      authors_with_events = plan.authors,
      events = plan.events,
      largest_author_events = plan.largest,
    );
    self.reported = Some(report);
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use argus_nostr::Sensitive;
  use argus_obs::VanishConfig;

  use super::*;

  #[test]
  fn the_clock_of_a_source_starts_with_ingest() {
    let source = || Sensitive::new("relay-a".to_owned());
    let metrics = Metrics::new(["relay-a".to_owned()], []).unwrap();
    let read = || {
      metrics
        .ingest_vanish_last_read_timestamp_seconds
        .with_label_values(&["relay-a"])
        .get()
    };
    for (mode, expected) in [(VanishMode::Off, 0), (VanishMode::DryRun, 700)] {
      let config = Config {
        vanish: VanishConfig {
          mode,
          ..VanishConfig::default()
        },
        ..Config::default()
      };
      Requests::new(&config).watch(&[source()], 700, &metrics);
      assert_eq!(read(), expected);
    }
  }
}
