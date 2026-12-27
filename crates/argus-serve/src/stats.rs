//! The public statistics, `GET /api/stats`: four fixed periods, counted on a timer.
//!
//! A visitor never causes a search: every request gets the same bytes from memory, whatever its
//! query string. One count runs at a time, with a client of its own ([`REQUEST_TIMEOUT`]) and
//! outside the slots of `/api/aggregate`. A failed or partial count never replaces the last good
//! one; a period missed [`MAX_MISSES`] times in a row leaves the answer, so old numbers cannot
//! stay. Nothing is written to disk. What may be named is decided in [`argus_os::stats`]; the
//! hidden list is in no log, metric or answer.

use std::{
  sync::Mutex,
  time::{Duration, Instant},
};

use argus_os::stats::{Count, Hidden, Period, stats_body};
use argus_proto::ServeConfig;
use http_body_util::Full;
use hyper::{HeaderMap, Response, StatusCode, body::Bytes, header};

use crate::{Failure, Result, Server, index::Index, metrics::Metrics, web};

/// The client gives a count up after this; OpenSearch does before (10 s, 12 s).
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// The pause between two counts, and between two looks at a bot list that is not loaded yet.
const PAUSE: Duration = Duration::from_secs(5);
const WAIT_FOR_BOTS: Duration = Duration::from_secs(1);
/// A period without numbers is tried again after this, doubled per further failure up to its
/// interval.
const RETRY: Duration = Duration::from_secs(60);
/// Counts missed in a row after which a period leaves the answer.
const MAX_MISSES: u32 = 3;

/// Before the first count.
const LOADING: Failure = Failure::new(503, "stats_loading", "error: statistics not counted yet");
/// No period has numbers.
const UNAVAILABLE: Failure =
  Failure::new(503, "stats_unavailable", "error: statistics unavailable");

/// How often a period is counted.
fn every(period: Period) -> Duration {
  Duration::from_secs(match period {
    Period::Day => 5 * 60,
    Period::Week => 15 * 60,
    Period::Month | Period::Year => 60 * 60,
  })
}

struct Slot {
  period: Period,
  count: Option<Count>,
  due: Instant,
  /// Counts failed in a row, since the last good one or since the period left the answer.
  misses: u32,
}

#[derive(serde::Serialize)]
struct Answer<'a> {
  /// Shortest first; a period without numbers is left out.
  periods: Vec<&'a Count>,
}

struct State {
  slots: [Slot; 4],
  /// The answer and its `ETag`, or why there is none.
  answer: Result<(Bytes, String)>,
}

impl State {
  /// Take the outcome of a count of `slots[at]`. True when the period leaves the answer.
  fn take(&mut self, at: usize, count: Option<Count>, now: Instant) -> bool {
    let slot = &mut self.slots[at];
    let interval = every(slot.period);
    let mut dropped = false;
    let mut wait = interval;
    if count.is_some() {
      slot.count = count;
      slot.misses = 0;
    } else {
      slot.misses += 1;
      if slot.count.is_some() && slot.misses >= MAX_MISSES {
        slot.count = None;
        slot.misses = 1;
        dropped = true;
      }
      if slot.count.is_none() {
        wait = RETRY
          .saturating_mul(1 << (slot.misses - 1).min(8))
          .min(interval);
      }
    }
    slot.due = now + wait;
    self.answer = self.render();
    dropped
  }

  fn render(&self) -> Result<(Bytes, String)> {
    let periods: Vec<_> = self
      .slots
      .iter()
      .filter_map(|slot| slot.count.as_ref())
      .collect();
    if periods.is_empty() {
      return Err(UNAVAILABLE);
    }
    let body = serde_json::to_vec(&Answer { periods }).map_err(|_| Failure::UNAVAILABLE)?;
    let etag = web::etag_of(&body, "t");
    Ok((body.into(), etag))
  }
}

pub(crate) struct Stats {
  index: Index,
  hidden: Hidden,
  state: Mutex<State>,
}

impl Stats {
  /// `index` is not serve's own: a count may take longer than its requests.
  pub fn new(index: Index, config: &ServeConfig, metrics: &Metrics) -> Self {
    let due = Instant::now();
    for period in Period::ALL {
      metrics.stats_seconds.with_label_values(&[period.name()]);
      metrics.stats_success.with_label_values(&[period.name()]);
      metrics
        .stats_counts
        .with_label_values(&[period.name(), "ok"]);
    }
    Self {
      index,
      hidden: Hidden::parse(config.stats_hidden.expose()),
      state: Mutex::new(State {
        slots: Period::ALL.map(|period| Slot {
          period,
          count: None,
          due,
          misses: 0,
        }),
        answer: Err(LOADING),
      }),
    }
  }

  /// The answer to `GET /api/stats`: the same bytes for everybody.
  pub fn reply(&self, headers: &HeaderMap) -> Result<Response<Full<Bytes>>> {
    let (body, etag) = self.state.lock().unwrap().answer.clone()?;
    let builder = Response::builder()
      .header(header::CACHE_CONTROL, "public, max-age=60")
      .header(header::ETAG, etag.as_str());
    let reply = if web::matches_etag(headers, &etag) {
      builder
        .status(StatusCode::NOT_MODIFIED)
        .body(Full::default())
    } else {
      builder
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(body))
    };
    reply.map_err(|_| Failure::UNAVAILABLE)
  }

  /// Count the period that has waited longest, if one is due at `clock`. Returns how long to
  /// wait before the next step.
  async fn step(&self, server: &Server, clock: Instant) -> Duration {
    // without the list, a person with ten bots would pass for eleven authors
    let Ok(bots) = server.bots.current() else {
      return WAIT_FOR_BOTS;
    };
    let Some((at, period, due)) = self
      .state
      .lock()
      .unwrap()
      .slots
      .iter()
      .enumerate()
      .map(|(at, slot)| (at, slot.period, slot.due))
      .min_by_key(|(_, _, due)| *due)
    else {
      return RETRY;
    };
    if due > clock {
      return due - clock;
    }
    let started = Instant::now();
    let now = server.views.now();
    let counted = match server.views.selected() {
      Ok(_) => {
        let body = stats_body(period, now, &bots, &self.hidden);
        self
          .index
          .stats(argus_os::mapping::EVENTS_ALIAS, &body, period, now)
          .await
          .map_err(|error| crate::os::error_kind(&error))
      }
      // no index that can be searched now
      Err(_) => Err("no_view"),
    };
    let range = period.name();
    let metrics = &server.metrics;
    metrics
      .stats_seconds
      .with_label_values(&[range])
      .observe(started.elapsed().as_secs_f64());
    metrics
      .stats_counts
      .with_label_values(&[range, counted.as_ref().err().unwrap_or(&"ok")])
      .inc();
    match &counted {
      Ok(_) => metrics
        .stats_success
        .with_label_values(&[range])
        .set(i64::try_from(now).unwrap_or(i64::MAX)),
      Err(kind) => tracing::warn!(phase = "stats_failed", range, kind),
    }
    let dropped = self.state.lock().unwrap().take(at, counted.ok(), clock);
    if dropped {
      tracing::warn!(phase = "stats_dropped", range);
    }
    PAUSE
  }

  /// Count every period, as if all were due (tests).
  #[cfg(test)]
  pub async fn count_all(&self, server: &Server) {
    // a test may take longer than a view stays fresh
    server.views.poll_now().await;
    let clock = Instant::now();
    for slot in &mut self.state.lock().unwrap().slots {
      slot.due = clock;
    }
    for _ in Period::ALL {
      self.step(server, clock).await;
    }
  }
}

/// Keep the statistics current; does nothing when they are off.
pub(crate) async fn run(server: &Server) {
  let Some(stats) = &server.stats else {
    return std::future::pending().await;
  };
  loop {
    let wait = stats.step(server, Instant::now()).await;
    tokio::time::sleep(wait).await;
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use argus_nostr::{Event, Sensitive};
  use serde_json::{Value, json};

  use super::*;
  use crate::test_fixture::{fake, publish, signed, test_server_with};

  /// The key of author `n`.
  fn author(n: u16) -> [u8; 32] {
    let mut key = [1; 32];
    key[..2].copy_from_slice(&n.to_be_bytes());
    key
  }

  fn post(by: u16, at: u64, client: &str, tag: &str) -> Event {
    let text = format!("今日は良い天気です {client} {tag} {at}");
    let tags: &[&[&str]] = &[&["client", client], &["t", tag]];
    signed(&text, 1, at, tags, author(by))
  }

  fn bot(by: u16, at: u64) -> Event {
    signed(r#"{"name":"b","bot":true}"#, 0, at, &[], author(by))
  }

  fn config(hidden: &str) -> ServeConfig {
    ServeConfig {
      stats: true,
      stats_hidden: Sensitive::new(hidden.into()),
      ..ServeConfig::default()
    }
  }

  /// A server whose index holds `events`, its bot list read.
  async fn server(hidden: &str, events: &[Event]) -> Arc<Server> {
    let server = test_server_with(config(hidden));
    publish(&server, 2, events.iter().cloned().zip(2..)).await;
    server.bots.step(&server).await.unwrap();
    server
  }

  fn stats(server: &Server) -> &Stats {
    server.stats.as_ref().unwrap()
  }

  async fn count(server: &Server) {
    stats(server).count_all(server).await;
  }

  fn body(server: &Server) -> String {
    let answer = stats(server).state.lock().unwrap().answer.clone();
    String::from_utf8(answer.unwrap().0.to_vec()).unwrap()
  }

  /// The period `range` of the answer.
  fn answer(server: &Server, range: &str) -> Value {
    let answer: Value = serde_json::from_str(&body(server)).unwrap();
    let periods = answer["periods"].as_array().unwrap();
    periods
      .iter()
      .find(|period| period["range"] == range)
      .cloned()
      .unwrap_or_default()
  }

  fn now() -> u64 {
    crate::view::unix_now()
  }

  #[tokio::test]
  async fn a_row_with_10_authors_is_folded_and_one_with_11_is_shown() {
    let at = now() - 60;
    let mut events: Vec<_> = (0..11).map(|n| post(n, at, "eleven", "e")).collect();
    // more posts, by one author less
    events.extend((0..20).map(|n| post(n % 10, at - u64::from(n), "ten", "t")));
    let server = server("", &events).await;
    count(&server).await;
    for range in ["24h", "7d", "30d", "1y"] {
      let answer = answer(&server, range);
      assert_eq!(answer["total"], 31, "{answer}");
      assert_eq!(
        answer["clients"],
        json!({"top": [["eleven", 11]], "other": 20, "none": 0})
      );
      let hashtags = (range != "24h").then(|| json!([["e", 11]]));
      assert_eq!(answer.get("hashtags"), hashtags.as_ref(), "{range}");
      let bars = answer["times"].as_array().unwrap();
      let posts: u64 = bars.iter().map(|bar| bar[1].as_u64().unwrap()).sum();
      assert_eq!(posts, 31);
    }
  }

  #[tokio::test]
  async fn ten_bots_and_one_person_do_not_pass() {
    let at = now() - 60;
    let mut events: Vec<_> = (0..11).map(|n| post(n, at, "botnet", "b")).collect();
    let people = events.clone();
    events.extend((1..11).map(|n| bot(n, at - 60)));
    let folded = server("", &events).await;
    count(&folded).await;
    let week = answer(&folded, "7d");
    assert_eq!(
      week["clients"],
      json!({"top": [], "other": 11, "none": 0}),
      "{week}"
    );
    assert_eq!((&week["hashtags"], &week["bots"]), (&json!([]), &json!(10)));
    // the same posts by people
    let shown = server("", &people).await;
    count(&shown).await;
    assert_eq!(answer(&shown, "7d")["hashtags"], json!([["b", 11]]));
  }

  /// Without the bot list nothing is counted: ten bots would pass.
  #[tokio::test]
  async fn the_first_count_waits_for_the_bot_list() {
    let server = test_server_with(config(""));
    publish(&server, 2, [(post(1, now() - 60, "c", "t"), 2)]).await;
    server.bots.unload();
    count(&server).await;
    let loading = stats(&server).reply(&HeaderMap::new()).unwrap_err();
    assert_eq!((loading.status, loading.code), (503, "stats_loading"));
    server.bots.step(&server).await.unwrap();
    count(&server).await;
    assert!(stats(&server).reply(&HeaderMap::new()).is_ok());
  }

  #[derive(Clone, Default)]
  struct Log(Arc<Mutex<Vec<u8>>>);

  impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
      self.0.lock().unwrap().extend_from_slice(bytes);
      Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
      Ok(())
    }
  }

  /// Neither the number of authors nor the hidden list is in the answer, the log or a metric,
  /// also when counts fail.
  #[tokio::test]
  async fn the_number_of_authors_and_the_hidden_list_are_nowhere() {
    // 97 authors of 3 posts each, at a fixed time so that no other number is 97
    let at = 1_800_000_000;
    let events: Vec<_> = (0..291)
      .map(|n| post(n % 97, at - 60 - u64::from(n / 97), "app", "tag"))
      .chain((0..12).map(|n| post(n, at - 120, "hushedapp", "hushedtag")))
      .collect();
    // from before the server is made: it reads the hidden list then
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
      .without_time()
      .with_max_level(tracing::Level::TRACE)
      .with_writer(move || writer.clone())
      .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let server = server("hushedtag, HushedApp", &events).await;
    server
      .views
      .clock
      .store(at, std::sync::atomic::Ordering::Relaxed);
    count(&server).await;
    let answers = body(&server);
    for _ in 0..MAX_MISSES {
      for _ in Period::ALL {
        fake(&server).fail("stats", || argus_os::Error::Status {
          status: 400,
          kind: Some("hushedtag".into()),
          reason: Some("hushedapp 97".into()),
        });
      }
      count(&server).await;
    }
    drop(guard);
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(
      log.contains("stats_failed") && log.contains("stats_dropped"),
      "{log}"
    );
    let metrics: String = String::from_utf8(server.metrics.encode())
      .unwrap()
      .lines()
      .filter(|line| line.contains("argus_serve_stats_") && !line.contains("_seconds"))
      .collect();
    assert!(metrics.contains("stats_counts_total"));
    assert!(answers.contains(r#"["app",291]"#), "{answers}");
    for (place, text) in [("answer", &answers), ("log", &log), ("metrics", &metrics)] {
      let mut numbers = text.split(|c: char| !c.is_ascii_digit());
      assert!(numbers.all(|number| number != "97"), "{place}: {text}");
      assert!(!text.to_lowercase().contains("hushed"), "{place}: {text}");
    }
  }

  #[tokio::test]
  async fn hidden_words_free_their_place() {
    let at = now() - 60;
    // 21 names, each by 11 authors; name0 has the most posts
    let events: Vec<_> = (0..21_u16)
      .flat_map(|name| {
        let posts = if name == 0 { 22 } else { 11 };
        (0..posts).map(move |n| {
          let name = format!("name{name}");
          post(n % 11, at - u64::from(n), &name, &name)
        })
      })
      .collect();
    let all = server("", &events).await;
    let hiding = server("#Name0", &events).await;
    count(&all).await;
    count(&hiding).await;
    let names = |server: &Server| -> Vec<Vec<String>> {
      let week = answer(server, "7d");
      [&week["clients"]["top"], &week["hashtags"]]
        .into_iter()
        .map(|rows| {
          let rows = rows.as_array().unwrap().iter();
          rows
            .map(|row| row[0].as_str().unwrap().to_owned())
            .collect()
        })
        .collect()
    };
    for names in names(&all) {
      assert_eq!((names.len(), names[0].as_str()), (20, "name0"));
    }
    for names in names(&hiding) {
      assert_eq!(names.len(), 20);
      assert!(!names.contains(&"name0".to_owned()));
    }
    // its posts are still counted, without the name
    let week = answer(&hiding, "7d");
    assert_eq!(week["clients"]["other"], 22);
    assert_eq!(week["total"], answer(&all, "7d")["total"]);
  }

  #[tokio::test]
  async fn a_deleted_post_is_gone_at_the_next_count() {
    let at = now() - 60;
    let events: Vec<_> = (0..12).map(|n| post(n, at, "app", "tag")).collect();
    let server = server("", &events).await;
    count(&server).await;
    assert_eq!(answer(&server, "7d")["hashtags"], json!([["tag", 12]]));
    fake(&server).remove(&[events[0].id]);
    count(&server).await;
    assert_eq!(answer(&server, "7d")["hashtags"], json!([["tag", 11]]));
    // with the eleventh author gone the name goes too
    fake(&server).remove(&[events[1].id]);
    count(&server).await;
    let week = answer(&server, "7d");
    assert_eq!(
      (&week["hashtags"], &week["total"]),
      (&json!([]), &json!(10))
    );
  }

  #[tokio::test]
  async fn a_partial_or_timed_out_answer_never_replaces_a_good_one() {
    let events = [post(1, now() - 60, "app", "tag")];
    let server = server("", &events).await;
    count(&server).await;
    let good = body(&server);
    fake(&server).index([(post(2, now() - 60, "app", "tag"), 9)]);
    for error in [
      (|| argus_os::Error::Incomplete) as fn() -> argus_os::Error,
      || argus_os::Error::Timeout,
    ] {
      for _ in Period::ALL {
        fake(&server).fail("stats", error);
      }
      count(&server).await;
      assert_eq!(body(&server), good);
    }
    count(&server).await;
    assert_eq!(answer(&server, "24h")["total"], 2);
  }

  /// The clock of one period: its interval while there are numbers, also after a miss; gone after
  /// three misses in a row, and then tried again soon.
  #[tokio::test]
  async fn a_period_missed_three_times_leaves_the_answer() {
    let events = [post(1, now() - 60, "app", "tag")];
    let server = server("", &events).await;
    count(&server).await;
    let good = answer(&server, "24h");
    let mut state = stats(&server).state.lock().unwrap();
    let count = state.slots[0].count.clone();
    let clock = Instant::now();
    let wait = |state: &State| state.slots[0].due - clock;
    for _ in 1..MAX_MISSES {
      assert!(!state.take(0, None, clock));
      assert_eq!(wait(&state), every(Period::Day));
      assert_eq!(state.slots[0].count, count);
    }
    assert!(state.take(0, None, clock));
    assert_eq!(wait(&state), RETRY);
    assert!(!state.take(0, None, clock));
    assert_eq!(wait(&state), 2 * RETRY);
    for _ in 0..20 {
      state.take(0, None, clock);
    }
    assert_eq!(wait(&state), every(Period::Day));
    drop(state);
    assert_eq!(answer(&server, "24h"), Value::Null);
    assert_ne!(answer(&server, "7d"), Value::Null);
    let mut state = stats(&server).state.lock().unwrap();
    for at in 1..4 {
      for _ in 0..MAX_MISSES {
        state.take(at, None, clock);
      }
    }
    let gone = state.answer.as_ref().unwrap_err();
    assert_eq!((gone.status, gone.code), (503, "stats_unavailable"));
    // back with the next good count
    state.take(0, count, clock);
    drop(state);
    assert_eq!(answer(&server, "24h"), good);
  }

  /// One count a step, the longest waiting first, and none before it is due.
  #[tokio::test]
  async fn one_period_is_counted_at_a_time() {
    let server = server("", &[post(1, now() - 60, "app", "tag")]).await;
    let clock = Instant::now();
    for n in 1..=4 {
      assert_eq!(stats(&server).step(&server, clock).await, PAUSE);
      let answer: Value = serde_json::from_str(&body(&server)).unwrap();
      assert_eq!(answer["periods"].as_array().unwrap().len(), n);
    }
    let wait = stats(&server).step(&server, clock).await;
    assert_eq!(wait, every(Period::Day));
  }
}
