mod reactions;
mod relay;
pub mod score_spool;
mod vanish;

use std::{
  collections::{BTreeSet, btree_map::Entry},
  path::Path,
  sync::Arc,
  thread,
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use argus_artemis::{
  SourceMessage, SourceReceiver,
  spool::{Spool, ensure_directory},
};
use argus_minos::Pipeline;
use argus_nostr::{EventId, Sensitive};
use argus_obs::{Config, Metrics, SourceTransport, shutdown};
use argus_panoptes::{
  BACKUP_RETRY_SECONDS, Backup, BackupSchedule, Changes, EventsCopy, Options, ReactionKey,
  Recovery, Startup, Writer, newest_export, write_metrics,
};
use argus_proto::{Judged, ReconcileRequest, Rejection, SourceAction, SourceId, Verdict, Via};
use argus_rules::{Denylist, VANISH_KIND, records_invalid};
use score_spool::ScoreSpool;
use tokio::sync::mpsc::error::TryRecvError;

/// Stored events read each second for replies when the counting of reactions begins.
const REPLY_SCAN_EVENTS: u32 = 5000;

const IDLE: Duration = Duration::from_millis(25);
const DAY: u64 = 86_400;
const LIVE_BATCHES_BEFORE_SPOOL: usize = 8;
/// Score records in one journal record (design §5.3).
const SCORE_RECORDS: usize = 500;
/// Event batches in a row after which the score spool gets a turn of its own.
const EVENT_BATCHES_BEFORE_SCORES: usize = 8;

pub fn run(
  config: &Config,
  recovery: Recovery<'_>,
  once: bool,
  mut live: Option<SourceReceiver>,
  mirror_metrics: Arc<argus_mirror::Metrics>,
) -> Result<()> {
  let normal = matches!(recovery, Recovery::Normal);
  // `--restore-events` is one-shot: it ends after the replay, as with `--once`, so the runbook's
  // next step can start the service. (`--accept-meta-loss` may start the long run itself.)
  let once = once || matches!(recovery, Recovery::RestoreEvents(_));
  let mut denylist = config.denylist()?;
  let mut pipeline = pipeline_for(config, &denylist);
  let metrics = Arc::new(Metrics::new(
    config
      .sources
      .iter()
      .map(|s| s.id.expose().clone())
      .chain([config.backfill_source.expose().clone()]),
    pipeline.names(),
  )?);
  let root = &config.data_dir;
  let options = Options {
    root: root.clone(),
    backup: config
      .backup_dir
      .clone()
      .unwrap_or_else(|| root.with_extension("backup")),
  };
  // Known before the open, so that safety mode reports it too.
  metrics
    .backup_last_success_timestamp_seconds
    .set(newest_export(&options.backup).unwrap_or(0) as i64);
  let mut writer = match Writer::open(options, recovery, &metrics)? {
    Startup::Ready(writer) => writer,
    Startup::Safe { _lock } => {
      write_metrics(root, &metrics)?;
      if !once {
        // Wait for an operator. A stop request ends the wait; the latch stays in place.
        while !shutdown::requested() {
          thread::sleep(IDLE);
        }
        tracing::info!(phase = "shutdown_finished", safe_mode = true);
        return Ok(());
      }
      bail!("metadata safety mode is active");
    }
  };
  writer.set_gone_retention(Duration::from_secs(
    config.gone_retention_days.get().saturating_mul(DAY),
  ));
  // Declared after the writer, so they are dropped, and so stopped, before it: both read
  // events.redb.
  let mut events_copy: Option<EventsCopy> = None;
  let mut mirror = if normal && config.opensearch.mirror_enabled() {
    let handle = argus_mirror::start(argus_mirror::Options {
      url: config.opensearch.url.clone(),
      credentials_file: config.opensearch.credentials_file.clone(),
      timeout: Duration::from_millis(config.opensearch.timeout_ms),
      db: writer.database(),
      root: root.clone(),
      committed: writer.committed(),
      metrics: Arc::clone(&mirror_metrics),
    })?;
    let progress = Arc::clone(&mirror_metrics.progress);
    writer.set_mirrored(Box::new(move || {
      progress
        .acked_seq
        .load(std::sync::atomic::Ordering::Acquire)
    }));
    Some(handle)
  } else {
    None
  };
  let newest_copy = writer.newest_events_copy();
  let mut copy_day = newest_copy.map_or(0, |(_, created_at)| created_at / DAY);
  // The copy alert reads the newest copy, also one taken before this start.
  if let Some((_, created_at)) = newest_copy {
    metrics
      .events_copy_last_success_timestamp_seconds
      .set(created_at as i64);
  }
  metrics
    .journal_archive_bytes
    .set(writer.archive_bytes() as i64);
  // When the archive size and the day of the copy are looked at next.
  let mut copy_check_due = Instant::now();
  let spools = spools(config)?;
  for (id, _) in writer
    .payload()
    .spool
    .iter()
    .filter(|(_, position)| !position.complete)
  {
    ensure!(
      spools.iter().any(|source| &source.id == id),
      "partially consumed spool is not configured"
    );
  }
  for spool in &spools {
    argus_backfill::cleanup_staging(&spool.directory)?;
    if let Some(position) = writer.payload().spool.get(&spool.id) {
      spool.acknowledge(position)?;
    }
  }
  let score_spool = match config.score_spool_dir() {
    Some(directory) => {
      let directory = ensure_directory(&config.data_dir, directory)?;
      ensure!(
        score_spool_apart(
          &directory,
          &ensure_directory(&config.data_dir, &config.data_dir)?,
          &spools
        ),
        "score spool directory must be apart from the data directory and every spool directory"
      );
      let spool = ScoreSpool::new(&directory);
      if let Some(position) = &writer.payload().score_spool {
        spool.acknowledge(position)?;
      }
      Some(spool)
    }
    None => {
      ensure!(
        writer
          .payload()
          .score_spool
          .as_ref()
          .is_none_or(|position| position.complete),
        "partially consumed score spool is not configured"
      );
      None
    }
  };
  if config.reactions.enabled {
    let file = config
      .reactions
      .secret_file
      .as_deref()
      .context("reactions.secret_file is not set")?;
    let text = std::fs::read_to_string(file).context("read reactions.secret_file")?;
    writer.set_reaction_key(ReactionKey::parse(&text)?, &denylist, &metrics)?;
  }
  let runtime = relay::Runtime::new(config, Arc::clone(&metrics));
  if runtime.has_relays() && !once {
    let (output, input) = argus_artemis::channel(config.artemis_capacity);
    live = Some(input);
    runtime.start(
      output,
      writer
        .payload()
        .store_id
        .as_deref()
        .expect("initialized writer"),
      writer.payload().batch,
      &writer.payload().spool,
    )?;
  }
  tracing::info!(phase = "writer_ready", generation = writer.payload().batch);
  // A weekly step that stopped ingest ends here; then the schedule for the next one.
  argus_panoptes::weekly_check::ready(root, argus_panoptes::weekly_check_now())?;
  let mut weekly = match config.weekly_meta_check.filter(|_| !once) {
    Some(schedule) => Some((
      schedule,
      argus_panoptes::weekly_check::load_or_init(root, runtime.now())?,
    )),
    None => None,
  };
  let mut next_spool = 0;
  let mut live_only_batches = 0;
  let mut batches_since_scores = 0;
  let mut maintenance_due = Instant::now();
  let mut schedule = BackupSchedule::new(backup_retry_seconds());
  // The export running beside the writer. Declared after the writer, so it is dropped, and so
  // stopped, before the metadata file it reads.
  let mut export: Option<Backup> = None;
  let mut last_live = None;
  let mut idle_metrics_due = Instant::now();
  let limit = config.batch_events.min(config.panoptes_capacity);
  let batch_size = limit.get();
  let spool_limit = config
    .spool_batch_events
    .get()
    .min(config.artemis_capacity.get())
    .min(batch_size);
  let batch_time = Duration::from_millis(config.batch_millis.get());
  let upkeep_period = Duration::from_secs(config.maintenance_seconds.get());

  let mut vanish = vanish::Requests::new(config);
  let relay_sources: Vec<SourceId> = runtime.relay_ids();
  vanish.watch(&relay_sources, runtime.now(), &metrics);
  let mut settle_due = Instant::now();
  let mut maintenance_clock = runtime.now();
  loop {
    if shutdown::requested() {
      // Between batches: nothing is half built, so no partial batch can be committed.
      if let Some(export) = export.take() {
        export.stop(&metrics);
      }
      if let Some(copy) = events_copy.take() {
        copy.stop(&metrics);
      }
      if let Some(mirror) = mirror.take() {
        // Let the mirror write the last commits, so search does not stay behind while ingest is
        // down; its source writer then says where the index is.
        let max_seq = writer.payload().max_seq;
        if !mirror.wait_for(
          max_seq,
          Duration::from_secs(config.mirror_drain_seconds),
          || {},
        ) {
          tracing::warn!(phase = "mirror_drain_incomplete", max_seq);
        }
        mirror.stop();
      }
      return stop(
        writer,
        &mut live,
        root,
        &metrics,
        once,
        config.shutdown_seconds.get(),
      );
    }
    ensure!(!runtime.startup_failed(), "relay startup staging blocked");
    let now = runtime.now();
    if let Some((schedule, state)) = weekly.as_mut()
      && argus_panoptes::weekly_check::due(now, config.monthly_night_utc, schedule, state)
    {
      // D46: the check needs a stopped store. Stop the normal way at the top of the loop, then the
      // binary starts itself again and checks before it opens the store.
      argus_panoptes::weekly_check::request(root, state, now)?;
      tracing::info!(
        phase = "weekly_check_requested",
        generation = writer.payload().batch
      );
      shutdown::request_restart();
      continue;
    }
    if runtime.writer_held() {
      thread::sleep(IDLE);
      continue;
    }
    if runtime.metrics_changed() {
      write_metrics(root, &metrics)?;
    }
    let more_maintenance = if Instant::now() >= maintenance_due
      || runtime.manual_clock() && now != maintenance_clock
      || writer.vanish_pending()
    {
      match config.denylist() {
        Ok(list) if list != denylist => {
          pipeline = pipeline_for(config, &list);
          denylist = list;
          writer.forget_reactions(denylist.keys().map(|pubkey| (pubkey, u64::MAX)), &metrics)?;
          tracing::info!(phase = "denylist_reloaded");
        }
        // Keep applying the last valid file, including expiry.
        Err(error) => tracing::warn!(%error, "denylist reload failed"),
        Ok(_) => (),
      }
      let more = writer.maintain(
        &denylist,
        pipeline.version(),
        now,
        limit,
        &shutdown::requested,
        &metrics,
      )?;
      if !more {
        maintenance_due = Instant::now() + upkeep_period;
        maintenance_clock = now;
      }
      more
    } else {
      false
    };

    if config.reactions.enabled && Instant::now() >= settle_due {
      settle_due = Instant::now() + Duration::from_secs(1);
      writer.settle_reactions(
        &relay_sources,
        config.reactions.documents_per_second.get(),
        REPLY_SCAN_EVENTS,
        &metrics,
      )?;
    }

    let mut batch = Changes::default();
    let mut upstream = UpstreamMessages::new(now, last_live);
    let deadline = Instant::now() + batch_time;
    let reserve_spool = live_only_batches >= LIVE_BATCHES_BEFORE_SPOOL;
    let mut count = drain_live(
      &mut live,
      batch_size - usize::from(reserve_spool),
      deadline,
      &mut batch,
      &pipeline,
      &metrics,
      &mut upstream,
    );
    let mut spool_events = None;
    if (once || runtime.spool_ready())
      && (reserve_spool || count < batch_size && (count == 0 || Instant::now() < deadline))
    {
      let chunk_limit = if reserve_spool {
        1
      } else {
        (batch_size - count).min(spool_limit)
      };
      for _ in 0..spools.len() {
        let spool = &spools[next_spool];
        next_spool = (next_spool + 1) % spools.len();
        if let Some(chunk) = spool.read(
          writer.payload().spool.get(&spool.id),
          chunk_limit,
          config.absolute_input_bytes,
        )? {
          let (send, receive) = argus_artemis::channel(config.artemis_capacity);
          for event in chunk.events {
            send
              .try_send(SourceMessage::Event(event))
              .map_err(|_| anyhow::anyhow!("spool chunk exceeded the channel capacity"))?;
          }
          drop(send);
          if chunk.rejected != 0 {
            metrics
              .ingest_spool_rejected_total
              .inc_by(chunk.rejected as u64);
            tracing::warn!(count = chunk.rejected, "invalid spool records skipped");
          }
          batch.spool = Some((spool.id.clone(), chunk.position));
          spool_events = Some(receive);
          break;
        }
      }
    }

    let mut spool_after_staged = None;
    if let Some(mut buffered) = spool_events {
      // Check live again after judging the bounded spool chunk.
      let room = batch_size - count - buffered.len();
      let mut judged = Changes::default();
      while let Ok(message) = buffered.try_recv() {
        apply(message, &mut judged, &pipeline, &metrics, &mut upstream);
      }
      drain_live(
        &mut live,
        room,
        deadline,
        &mut batch,
        &pipeline,
        &metrics,
        &mut upstream,
      );
      if upstream.staged_ready {
        // The spool already has a reserved turn. Commit it after the
        // staged groups received by either live drain.
        judged.spool = batch.spool.take();
        spool_after_staged = Some(judged);
      } else {
        batch.events.extend(judged.events);
      }
    } else if count > 0 || reserve_spool {
      count += drain_live(
        &mut live,
        batch_size - count,
        deadline,
        &mut batch,
        &pipeline,
        &metrics,
        &mut upstream,
      );
      while count < batch_size
        && !upstream.staged_ready
        && live.is_some()
        && Instant::now() < deadline
      {
        thread::sleep(IDLE.min(deadline.saturating_duration_since(Instant::now())));
        count += drain_live(
          &mut live,
          batch_size - count,
          deadline,
          &mut batch,
          &pipeline,
          &metrics,
          &mut upstream,
        );
      }
    }

    let consumed_spool = batch.spool.is_some() || spool_after_staged.is_some();
    live_only_batches = if reserve_spool || consumed_spool || count == 0 {
      0
    } else {
      live_only_batches + 1
    };
    let mut did_work = count > 0 || consumed_spool;
    // When no event batch was ready (design §5.3), or after a run of event batches, so live
    // traffic cannot starve it. Not held by the startup fence: annotations add no events.
    let score_turn = !did_work || batches_since_scores >= EVENT_BATCHES_BEFORE_SCORES;
    // Before the events they came with, whichever lane brought them.
    batch.vanish = vanish.honoured(upstream.vanish.drain(..), &metrics);
    if did_work {
      commit_batch(
        &mut writer,
        batch,
        now,
        &metrics,
        &spools,
        runtime.has_relays(),
      )?;
      batches_since_scores += 1;
    }
    let chunk = match &score_spool {
      Some(spool) if score_turn => {
        let chunk = spool.read(writer.payload().score_spool.as_ref(), SCORE_RECORDS)?;
        batches_since_scores = 0;
        chunk.map(|chunk| (spool, chunk))
      }
      _ => None,
    };
    if let Some((spool, chunk)) = chunk {
      if chunk.rejected != 0 {
        metrics
          .ingest_score_spool_rejected_total
          .inc_by(chunk.rejected as u64);
        tracing::warn!(
          count = chunk.rejected,
          "invalid score spool records skipped"
        );
      }
      writer.annotate(chunk.records, chunk.position, &metrics)?;
      if let Some(position) = &writer.payload().score_spool {
        spool.acknowledge(position)?;
      }
      did_work = true;
    }
    // Set when a removal gave up after a shutdown request: the flushes and bootstrap marks queued
    // behind it are not answered, so no worker takes the removal for committed.
    let mut removal_abandoned = false;
    // Before a flush below is answered: a pass that waits on that flush then sees the hints.
    runtime.note_rejected(upstream.hinted.drain(..));
    for message in std::mem::take(&mut upstream.requests) {
      match message {
        SourceMessage::Snapshot { request, reply } => {
          // A snapshot can read the whole store. After a shutdown request it is not started, and
          // one in progress gives up: the reply is dropped, so the window stays incomplete, and
          // the loop reaches its stop at the top.
          if !reply.is_closed() && !shutdown::requested() {
            let started =
              writer_request_started("snapshot", &request.source_id, None, Some(&request));
            let snapshot = writer.reconcile_snapshot(&request, now, &shutdown::requested)?;
            writer_request_finished("snapshot", &request.source_id, snapshot.is_some(), started);
            if let Some(snapshot) = snapshot {
              let _ = reply.send(Ok(snapshot));
            }
          }
        }
        SourceMessage::Resolve {
          source,
          ids,
          load_originals,
          reply,
        } => {
          // Like a snapshot: not started after a shutdown request, and given up in progress. The
          // dropped reply leaves the window incomplete.
          if !reply.is_closed() && !shutdown::requested() {
            let started = writer_request_started("resolve", &source, Some(ids.len()), None);
            let resolution = writer.resolve(
              &source,
              &ids,
              load_originals,
              now,
              pipeline.version(),
              &shutdown::requested,
            )?;
            writer_request_finished("resolve", &source, resolution.is_some(), started);
            if let Some(resolution) = resolution {
              let _ = reply.send(resolution);
            }
          }
        }
        // After the deletion requests received before them, so that one taken back stays out.
        SourceMessage::Reactions {
          source,
          reactions,
          progress,
        } => writer.count_reactions(&source, reactions, progress, &denylist, &metrics)?,
        SourceMessage::ReactionCursor { source, reply } => {
          let _ = reply.send(writer.reaction_state()?.progress.remove(&source));
        }
        SourceMessage::VanishRead { source } => {
          vanish.read(&source, &writer, now, &metrics)?;
          write_metrics(root, &metrics)?;
        }
        // A removal of kind 5 events reads the source's kind 5 rows of its window; after a
        // shutdown request that read gives up, and the IDs stay until a later pass.
        SourceMessage::Control(control) => {
          if !writer.reconcile_removal(control, &shutdown::requested, &metrics)? {
            removal_abandoned = true;
          }
        }
        SourceMessage::HistoryCursor { source, reply } => {
          let _ = reply.send(writer.history_cursor(&source)?);
        }
        SourceMessage::Kind5Windows {
          source,
          since,
          until,
          rows,
          reply,
        } => {
          // Reads the keys of a walked range: like a snapshot, not started after a shutdown
          // request and given up in progress, so the re-check stays unfinished.
          if !reply.is_closed() && !shutdown::requested() {
            let started = writer_request_started("kind5_windows", &source, None, None);
            let windows =
              writer.kind5_windows(&source, since, until, rows, &shutdown::requested)?;
            writer_request_finished("kind5_windows", &source, windows.is_some(), started);
            if let Some(windows) = windows {
              let _ = reply.send(windows);
            }
          }
        }
        SourceMessage::Bootstrap { .. } | SourceMessage::Flush(_) if removal_abandoned => {}
        SourceMessage::Bootstrap {
          source,
          mark,
          reply,
        } => {
          let _ = reply.send(writer.bootstrap(source, mark, &metrics)?);
        }
        SourceMessage::Flush(reply) => {
          write_metrics(root, &metrics)?;
          let _ = reply.send(writer.payload().batch);
        }
        SourceMessage::StagedLive {
          events,
          key,
          position,
          reply,
        } => {
          let mut staged = Changes::default();
          for event in events {
            apply(
              SourceMessage::Live(event),
              &mut staged,
              &pipeline,
              &metrics,
              &mut upstream,
            );
          }
          staged.staged.insert(key, position);
          writer.commit(staged, now, &metrics)?;
          runtime.note_rejected(upstream.hinted.drain(..));
          let _ = reply.send(writer.payload().batch);
        }
        SourceMessage::Event(_) | SourceMessage::Live(_) | SourceMessage::History { .. } => {
          unreachable!("events and cursors go into the batch")
        }
      }
    }
    if let Some(spool_batch) = spool_after_staged {
      commit_batch(
        &mut writer,
        spool_batch,
        now,
        &metrics,
        &spools,
        runtime.has_relays(),
      )?;
    }
    last_live = upstream.last_live;
    if export.as_ref().is_some_and(Backup::is_finished)
      && let Some(export) = export.take()
    {
      if let Some(reason) = export.finish(&metrics) {
        schedule.failed(now, reason);
      }
      write_metrics(root, &metrics)?;
    }
    if events_copy.as_ref().is_some_and(EventsCopy::is_finished)
      && let Some(copy) = events_copy.take()
    {
      if let Some(older) = copy.finish(&metrics) {
        writer.prune_archive(older.unwrap_or(0), &metrics);
      }
      write_metrics(root, &metrics)?;
    }
    if !once && events_copy.is_none() && export.is_none() && Instant::now() >= copy_check_due {
      copy_check_due = Instant::now() + Duration::from_secs(60);
      let today = runtime.now() / DAY;
      let archive = writer.archive_bytes();
      metrics.journal_archive_bytes.set(archive as i64);
      // Early: a full archive, or a gap in it (the copies before the gap cannot be restored).
      let early = (archive > config.journal_archive_max_bytes
        || metrics.journal_archive_gap.get() > 0)
        && writer
          .newest_events_copy()
          .is_none_or(|(_, at)| runtime.now().saturating_sub(at) >= 3600);
      if today > copy_day || early {
        copy_day = today;
        match writer.start_events_copy(shutdown::requested) {
          Ok(copy) => events_copy = Some(copy),
          Err(error) => {
            metrics.events_copy_failures_total.inc();
            tracing::warn!(phase = "events_copy_failed", %error);
          }
        }
      }
    }
    if !once
      && export.is_none()
      && events_copy.is_none()
      && let Some(day) = schedule.due(now)
    {
      schedule.started(day);
      if !writer.backup_exists(day) {
        match writer.start_backup(day, shutdown::requested, &metrics) {
          Ok(backup) => export = Some(backup),
          Err(reason) => {
            schedule.failed(now, reason);
            write_metrics(root, &metrics)?;
          }
        }
      }
    }

    if did_work || more_maintenance || Instant::now() >= idle_metrics_due {
      let pending = spools.iter().try_fold(0, |sum, spool| {
        Ok::<_, std::io::Error>(sum + spool.pending()?)
      })?;
      metrics.ingest_spool_pending.set(pending as i64);
      if let Some(spool) = &score_spool {
        let bytes = spool.pending_bytes(writer.payload().score_spool.as_ref())?;
        metrics.ingest_score_spool_pending_bytes.set(bytes as i64);
      }
      if let Some(received) = last_live {
        metrics
          .ingest_last_event_age_seconds
          .set(now.saturating_sub(received) as i64);
      }
      write_metrics(root, &metrics)?;
      idle_metrics_due = Instant::now() + upkeep_period;
    }
    if !did_work && !more_maintenance {
      if once && live.is_none() {
        if !writer.backup(now / DAY, &shutdown::requested, &metrics) {
          // The stop at the top of the loop reports the interrupted run.
          continue;
        }
        write_metrics(root, &metrics)?;
        if let Some(mirror) = mirror.take() {
          // The feeder of tests and tools: done once OpenSearch holds what was committed.
          let max_seq = writer.payload().max_seq;
          let reached = mirror.wait_for(
            max_seq,
            Duration::from_secs(config.mirror_once_wait_seconds),
            || {},
          );
          mirror.stop();
          ensure!(
            reached,
            "the mirror did not write max_seq {max_seq} to OpenSearch within \
             mirror_once_wait_seconds"
          );
        }
        (*writer).close()?;
        return Ok(());
      }
      thread::sleep(IDLE);
    }
  }
}

/// Stop at a batch boundary after a shutdown request.
///
/// Dropping the live receiver first tells every relay worker that the writer is gone. They
/// abandon the window they are scanning (reported as incomplete, never complete), and neither
/// send another message nor ask for a flush, so no checkpoint, receipt or schedule can advance
/// past data that was not committed. Events still in the channel are not committed; their source
/// positions did not advance, so they are fetched again after the restart. An unfinished spool
/// file keeps its committed byte offset.
fn stop(
  writer: Box<Writer>,
  live: &mut Option<SourceReceiver>,
  root: &Path,
  metrics: &Metrics,
  once: bool,
  bound_seconds: u64,
) -> Result<()> {
  tracing::info!(
    phase = "shutdown_started",
    generation = writer.payload().batch,
    bound_seconds
  );
  *live = None;
  write_metrics(root, metrics)?;
  (*writer).close()?;
  tracing::info!(phase = "shutdown_finished", safe_mode = false);
  // A drain that was cut short has not drained: do not report it as done.
  ensure!(
    !once,
    "ingest --once stopped by a shutdown request before the drain finished"
  );
  Ok(())
}

fn commit_batch(
  writer: &mut Writer,
  batch: Changes,
  now: u64,
  metrics: &Metrics,
  spools: &[Spool],
  has_relays: bool,
) -> Result<()> {
  let spool = batch.spool.as_ref().map(|(id, _)| id.clone());
  let receipts = batch.positions.keys().cloned().collect::<Vec<_>>();
  writer.commit(batch, now, metrics)?;
  if has_relays {
    for source in receipts {
      tracing::debug!(
        phase = "live_receipt_committed",
        source = source.expose(),
        generation = writer.payload().batch
      );
    }
  }
  if let Some(id) = spool {
    let source = spools
      .iter()
      .find(|source| source.id == id)
      .expect("known spool");
    source.acknowledge(&writer.payload().spool[&id])?;
  }
  Ok(())
}

fn pipeline_for(config: &Config, denylist: &Denylist) -> Pipeline {
  Pipeline::standard(
    config.absolute_input_bytes,
    config.size_limits,
    denylist.clone(),
  )
}

struct UpstreamMessages {
  now: u64,
  last_live: Option<u64>,
  requests: Vec<SourceMessage>,
  staged_ready: bool,
  /// Copies the judge rejected for their ID or signature without a durable `Invalid` row:
  /// each leaves an in-memory hint for its claimed ID on its relay (`Runtime::note_rejected`).
  hinted: Vec<(SourceId, EventId)>,
  /// Requests to vanish (kind 62), judged: they never go into the batch as events.
  vanish: Vec<Judged>,
}

impl UpstreamMessages {
  fn new(now: u64, last_live: Option<u64>) -> Self {
    Self {
      now,
      last_live,
      requests: Vec::new(),
      staged_ready: false,
      hinted: Vec::new(),
      vanish: Vec::new(),
    }
  }
}

fn drain_live(
  channel: &mut Option<SourceReceiver>,
  limit: usize,
  deadline: Instant,
  batch: &mut Changes,
  pipeline: &Pipeline,
  metrics: &Metrics,
  upstream: &mut UpstreamMessages,
) -> usize {
  let Some(receiver) = channel else {
    return 0;
  };
  let mut count = 0;
  for _ in 0..limit {
    if Instant::now() > deadline {
      break;
    }
    match receiver.try_recv() {
      Ok(message) => {
        apply(message, batch, pipeline, metrics, upstream);
        count += 1;
      }
      Err(TryRecvError::Empty) => break,
      Err(TryRecvError::Disconnected) => {
        *channel = None;
        metrics.artemis_channel_depth.set(0);
        return count;
      }
    }
  }
  metrics.artemis_channel_depth.set(receiver.len() as i64);
  count
}

fn apply(
  message: SourceMessage,
  batch: &mut Changes,
  pipeline: &Pipeline,
  metrics: &Metrics,
  upstream: &mut UpstreamMessages,
) {
  let track_position = matches!(message, SourceMessage::Live(_));
  match message {
    SourceMessage::StagedLive { .. } => {
      upstream.staged_ready = true;
      upstream.requests.push(message);
    }
    SourceMessage::Event(event) | SourceMessage::Live(event) => {
      match pipeline.evaluate(event, upstream.now, metrics) {
        Ok(judged) if judged.sourced.event.kind == VANISH_KIND => upstream.vanish.push(judged),
        Ok(judged) => {
          if matches!(
            judged.verdict,
            Verdict::Reject {
              reason: Rejection::Id | Rejection::Signature,
              ..
            }
          ) && !records_invalid(&judged)
          {
            upstream
              .hinted
              .push((judged.sourced.source_id.clone(), judged.sourced.event.id));
          }
          let event = &judged.sourced;
          if event.via == Via::Live {
            upstream.last_live = Some(event.received_at);
          }
          if track_position {
            let receipt = batch.positions.entry(event.source_id.clone()).or_default();
            receipt.live = receipt.live.max(Some(event.received_at));
          }
          batch.events.push(judged);
        }
        Err(_) => metrics.ingest_pre_rejected_total.inc(),
      }
    }
    // After the rows it covers in the channel, so it commits with them or later (never before).
    SourceMessage::History { source, low } => {
      batch.history.insert(source, low);
    }
    SourceMessage::Control(control)
      if matches!(control.action, SourceAction::UpdatePosition { .. }) =>
    {
      if let SourceAction::UpdatePosition { position } = control.action {
        match batch.positions.entry(control.source_id) {
          Entry::Occupied(mut current) => {
            let current = current.get_mut();
            current.live = current.live.max(position.live);
            current.spool = current.spool.max(position.spool);
          }
          Entry::Vacant(entry) => {
            entry.insert(position);
          }
        }
      }
    }
    message => upstream.requests.push(message),
  }
}

/// The score spool's files are deleted once read: it is never the data directory, and it neither
/// is, holds nor lies inside a spool of events.
fn score_spool_apart(directory: &Path, data_dir: &Path, spools: &[Spool]) -> bool {
  directory != data_dir
    && spools.iter().all(|spool| {
      !directory.starts_with(&spool.directory) && !spool.directory.starts_with(directory)
    })
}

fn spools(config: &Config) -> Result<Vec<Spool>> {
  let mut used_dirs = BTreeSet::new();
  let mut used_ids: BTreeSet<SourceId> = BTreeSet::new();
  let mut result = Vec::new();
  for source in &config.sources {
    if let SourceTransport::Spool { directory } = &source.transport {
      let directory = ensure_directory(&config.data_dir, directory)?;
      ensure!(
        used_dirs.insert(directory.clone()) && used_ids.insert(source.id.clone()),
        "spool directories and IDs must be distinct"
      );
      result.push(Spool {
        id: source.id.clone(),
        directory,
      });
    }
  }
  let directory = ensure_directory(&config.data_dir, &config.spool_dir())?;
  if used_dirs.insert(directory.clone()) {
    let id = Sensitive::new("local-spool".into());
    ensure!(!used_ids.contains(&id), "local-spool ID is already in use");
    result.push(Spool { id, directory });
  }
  Ok(result)
}

/// The back-off of a failed export; a test shortens it.
fn backup_retry_seconds() -> u64 {
  #[cfg(debug_assertions)]
  if let Some(seconds) = std::env::var("ARGUS_TEST_BACKUP_RETRY_SECONDS")
    .ok()
    .and_then(|value| value.parse().ok())
  {
    return seconds;
  }
  BACKUP_RETRY_SECONDS
}

fn unix_time() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap_or_default()
    .as_secs()
}

/// A reconcile request the writer answers between batches (a snapshot or a resolve) can take
/// long on a large store; these debug lines show when one ran and whether it was answered or
/// given up for a stop request. Counts only, never IDs.
fn writer_request_started(
  request: &'static str,
  source: &SourceId,
  ids: Option<usize>,
  snapshot: Option<&ReconcileRequest>,
) -> Instant {
  tracing::debug!(
    phase = "writer_request_started",
    request,
    source = source.expose(),
    ids,
    kind = snapshot.and_then(|snapshot| snapshot.kind),
    since = snapshot.map(|snapshot| snapshot.window.since),
    until = snapshot.map(|snapshot| snapshot.window.until)
  );
  Instant::now()
}

fn writer_request_finished(
  request: &'static str,
  source: &SourceId,
  answered: bool,
  started: Instant,
) {
  tracing::debug!(
    phase = "writer_request_finished",
    request,
    source = source.expose(),
    outcome = if answered { "answered" } else { "stopped" },
    ms = started.elapsed().as_millis() as u64
  );
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use super::*;

  #[test]
  fn the_score_spool_stays_apart_from_the_event_spools() {
    let spool = |directory: &str| Spool {
      id: Sensitive::new("s".into()),
      directory: PathBuf::from(directory),
    };
    let spools = [spool("/data/spool"), spool("/data/relay")];
    let data = Path::new("/data");
    assert!(score_spool_apart(
      Path::new("/data/score-spool"),
      data,
      &spools
    ));
    assert!(!score_spool_apart(data, data, &spools));
    assert!(!score_spool_apart(Path::new("/data/spool"), data, &spools));
    assert!(!score_spool_apart(
      Path::new("/data/spool/scores"),
      data,
      &spools
    ));
    assert!(!score_spool_apart(
      Path::new("/data/x"),
      data,
      &[spool("/data/x/inner")]
    ));
  }
}
