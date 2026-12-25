//! The bot list (`is:bot`, and the authors `/api/topics` leaves out): the authors whose newest
//! profile (kind 0) says `"bot": true` (NIP-24, the JSON boolean only). Posts are not rewritten
//! and the index is unchanged: the list is a [`PubkeySet`] like a `following:` list, a `terms`
//! query on `pubkey` for a search and one lookup per document for a live subscription
//! ([`argus_os::Bots`] is shared, so a live subscription reads the list of the moment).
//!
//! The first load reads the profiles with the word `bot` up to the published position P (a
//! profile with the flag has it). After that each step reads every profile published since
//! (the index keeps only an author's newest profile, so a changed one comes again with a higher
//! `origin_seq`): one with the flag adds its author, one without removes them. A full load runs
//! again every [`RELOAD`] (a deleted or expired profile leaves the list then), and when the store
//! changes or the index goes back. Until the first load `is:bot` and `-is:bot` answer
//! [`BOTS_LOADING`] and topics too. Neither the authors nor their profiles are logged.

use std::{
  collections::HashMap,
  sync::atomic::{AtomicBool, Ordering},
  time::{Duration, Instant},
};

use argus_nostr::Pubkey;
use argus_os::{Profile, PubkeySet};
use argus_query::{Expr, ExprKind, Is, ParsedQuery, Predicate};

use crate::{Failure, Result, Server};

/// How often new profiles are read.
const POLL: Duration = Duration::from_secs(5);
/// How often the whole list is loaded again.
const RELOAD: Duration = Duration::from_secs(3600);
/// Profiles per read: only the author, time and content are read (content is at most 64 KiB, a
/// profile usually far less).
const PAGE: usize = 500;
/// A failed full load is tried again after this, doubled per further failure up to
/// [`RETRY_FIRST_MAX`] before the list was ever loaded (`is:bot` and topics wait for it) and
/// [`RETRY_MAX`] after (the list stays and follows new profiles meanwhile).
const RETRY: Duration = Duration::from_secs(5);
const RETRY_FIRST_MAX: Duration = Duration::from_secs(60);
const RETRY_MAX: Duration = Duration::from_secs(300);
/// A list longer than this is logged: OpenSearch takes at most 65,536 `terms` by default.
const LARGE: usize = 50_000;
/// The most `is:bot` of one request (an HTTP page, or a REQ or COUNT over all its filters): each
/// is a `terms` query of the whole list (about 67 bytes an author).
pub(crate) const BOTS_MAX_USES: usize = 4;

/// `is:bot` (or topics) before the first load of the list.
pub(crate) const BOTS_LOADING: Failure =
  Failure::new(503, "search_unavailable", "error: search unavailable");
/// More than [`BOTS_MAX_USES`] `is:bot` in one request.
pub(crate) const BOTS_TOO_MANY: Failure = Failure::new(
  400,
  "too_many_bot_filters",
  "invalid: is:bot more than 4 times in one request",
);

/// Whether a profile's content says its author is a bot: a JSON object with `"bot": true`.
pub(crate) fn flagged(content: &str) -> bool {
  serde_json::from_str::<serde_json::Value>(content)
    .is_ok_and(|profile| profile.get("bot") == Some(&serde_json::Value::Bool(true)))
}

/// How many `is:bot` `query` has (also under a negation or an OR).
pub(crate) fn uses(query: &ParsedQuery) -> usize {
  fn walk(expr: &Expr) -> usize {
    match &expr.kind {
      ExprKind::Predicate { predicate } => usize::from(matches!(predicate, Predicate::Is(Is::Bot))),
      ExprKind::Not { child } => walk(child),
      ExprKind::And { children } | ExprKind::Or { children } => children.iter().map(walk).sum(),
    }
  }
  walk(&query.ast)
}

#[derive(Default)]
struct State {
  /// The flagged authors, with the `created_at` of the profile that flagged them.
  authors: HashMap<Pubkey, u64>,
  /// Profiles up to this `origin_seq` are read.
  position: u64,
  store_id: String,
  loaded_at: Option<Instant>,
  /// `authors` changed since the list was last published.
  dirty: bool,
  /// Full loads failed in a row, and when to try again.
  failures: u32,
  retry_at: Option<Instant>,
}

impl State {
  /// Take one profile into the list (the newest profile of an author decides).
  fn apply(&mut self, profile: &Profile) {
    let newer = self
      .authors
      .get(&profile.pubkey)
      .is_none_or(|at| profile.created_at >= *at);
    if !newer {
      return;
    }
    let changed = if flagged(&profile.content) {
      self
        .authors
        .insert(profile.pubkey, profile.created_at)
        .is_none()
    } else {
      self.authors.remove(&profile.pubkey).is_some()
    };
    self.dirty |= changed;
  }
}

#[derive(Default)]
pub(crate) struct BotList {
  pub bots: argus_os::Bots,
  loaded: AtomicBool,
  state: tokio::sync::Mutex<State>,
}

impl BotList {
  pub fn loaded(&self) -> bool {
    self.loaded.load(Ordering::Acquire)
  }

  /// [`BOTS_TOO_MANY`] when `queries` (one request) use `is:bot` too often, [`BOTS_LOADING`]
  /// when they use it and the list is not loaded yet.
  pub fn require<'a>(&self, queries: impl IntoIterator<Item = &'a ParsedQuery>) -> Result<()> {
    let n: usize = queries.into_iter().map(uses).sum();
    if n > BOTS_MAX_USES {
      return Err(BOTS_TOO_MANY);
    }
    if n > 0 && !self.loaded() {
      return Err(BOTS_LOADING);
    }
    Ok(())
  }

  /// As before the first load (tests).
  #[cfg(test)]
  pub fn unload(&self) {
    self.loaded.store(false, Ordering::Release);
    *self.state.try_lock().unwrap() = State::default();
  }

  /// The list now, or [`BOTS_LOADING`].
  pub fn current(&self) -> Result<std::sync::Arc<PubkeySet>> {
    if !self.loaded() {
      return Err(BOTS_LOADING);
    }
    Ok(self.bots.current())
  }

  /// One step of [`run`].
  pub async fn step(&self, server: &Server) -> std::result::Result<(), argus_os::Error> {
    self.step_by(server, PAGE).await
  }

  /// Read what was published since the last step, or load the whole list when it is due (first,
  /// hourly, on a new store or when the index went back), `page` profiles a read. A failed full
  /// load is tried again later (backing off), meanwhile new profiles still update the list.
  async fn step_by(
    &self,
    server: &Server,
    page: usize,
  ) -> std::result::Result<(), argus_os::Error> {
    let Ok(view) = server.views.selected() else {
      return Ok(());
    };
    let now = server.views.now();
    let index = &server.os.index;
    let mut state = self.state.lock().await;
    let moved = state.store_id != view.store_id || view.max_seq < state.position;
    let due = moved || state.loaded_at.is_none_or(|at| at.elapsed() >= RELOAD);
    let mut failed = None;
    let mut loaded_now = false;
    if due && state.retry_at.is_none_or(|at| Instant::now() >= at) {
      match full(index, &view, now, page).await {
        Ok(next) => {
          *state = next;
          loaded_now = true;
        }
        Err(error) => {
          state.failures += 1;
          let cap = if state.loaded_at.is_some() {
            RETRY_MAX
          } else {
            RETRY_FIRST_MAX
          };
          let wait = RETRY
            .saturating_mul(1 << (state.failures - 1).min(8))
            .min(cap);
          state.retry_at = Some(Instant::now() + wait);
          failed = Some(error);
        }
      }
    }
    // without a full load now, new profiles still update a list of this store
    if !loaded_now && state.loaded_at.is_some() && !moved {
      loop {
        let profiles = index
          .profiles(state.position, view.max_seq, now, page, false)
          .await?;
        for profile in &profiles {
          state.apply(profile);
          state.position = profile.origin_seq;
        }
        if profiles.len() < page {
          break;
        }
      }
      state.position = state.position.max(view.max_seq);
    }
    if state.dirty {
      state.dirty = false;
      self
        .bots
        .replace(PubkeySet::new(state.authors.keys().copied()));
      server.metrics.bot_authors.set(state.authors.len() as i64);
      if state.authors.len() > LARGE {
        tracing::warn!(phase = "bots_large", authors = state.authors.len());
      }
      self.loaded.store(true, Ordering::Release);
    }
    failed.map_or(Ok(()), Err)
  }
}

/// The whole list from the profiles with the word `bot` up to P.
async fn full(
  index: &crate::index::Index,
  view: &crate::view::View,
  now: u64,
  page: usize,
) -> std::result::Result<State, argus_os::Error> {
  let mut next = State {
    store_id: view.store_id.clone(),
    loaded_at: Some(Instant::now()),
    ..State::default()
  };
  let mut after = 0;
  loop {
    let profiles = index.profiles(after, view.max_seq, now, page, true).await?;
    for profile in &profiles {
      next.apply(profile);
      after = profile.origin_seq;
    }
    if profiles.len() < page {
      break;
    }
  }
  next.position = view.max_seq;
  // published even when empty: the list is loaded
  next.dirty = true;
  tracing::info!(phase = "bots_loaded", authors = next.authors.len());
  Ok(next)
}

/// Keep the bot list current, every [`POLL`].
pub(crate) async fn run(server: &Server) {
  loop {
    if let Err(error) = server.bots.step(server).await {
      tracing::warn!(phase = "bots_failed", error = %error);
    }
    tokio::time::sleep(POLL).await;
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use argus_nostr::Event;

  use super::*;
  use crate::test_fixture::{fake, signed, test_server_with};

  fn profile(key: u8, content: &str, at: u64) -> Profile {
    Profile {
      origin_seq: 1,
      pubkey: Pubkey::from_bytes([key; 32]),
      created_at: at,
      content: content.into(),
    }
  }

  /// NIP-24: only the JSON boolean `true` of a profile's `bot` counts.
  #[test]
  fn only_a_boolean_true_flags_a_bot() {
    for (content, bot) in [
      (r#"{"name":"x","bot":true}"#, true),
      (r#"{"bot":false}"#, false),
      (r#"{"bot":"true"}"#, false),
      (r#"{"bot":1}"#, false),
      (r#"{"name":"bot"}"#, false),
      ("not json", false),
      (r#"[{"bot":true}]"#, false),
    ] {
      assert_eq!(flagged(content), bot, "{content}");
    }
  }

  /// A newer profile with the flag adds its author, one without removes them, an older one
  /// changes nothing; a change marks the list to be published.
  #[test]
  fn the_newest_profile_decides() {
    let mut state = State::default();
    state.apply(&profile(1, r#"{"bot":true}"#, 10));
    assert!(std::mem::take(&mut state.dirty));
    state.apply(&profile(1, r#"{"bot":true}"#, 11));
    state.apply(&profile(2, r#"{"name":"a"}"#, 10));
    state.apply(&profile(1, r#"{"name":"a"}"#, 5));
    assert!(!state.dirty);
    assert!(state.authors.contains_key(&Pubkey::from_bytes([1; 32])));
    state.apply(&profile(1, r#"{"name":"a"}"#, 12));
    assert!(state.dirty && state.authors.is_empty());
  }

  /// Before the first load a query with `is:bot` is refused (503), any other is not; more than
  /// [`BOTS_MAX_USES`] in one request are refused (400) whatever the list.
  #[test]
  fn is_bot_waits_for_the_first_load_and_is_bounded() {
    let list = BotList::default();
    let parse = |q: &str| argus_query::parse(q).unwrap();
    assert_eq!(
      list.require([&parse("猫 -is:bot")]).unwrap_err().status,
      503
    );
    assert!(list.require([&parse("猫")]).is_ok());
    assert!(list.current().is_err());
    list.loaded.store(true, Ordering::Release);
    let four = parse("a is:bot -is:bot is:bots -is:bots");
    assert_eq!(uses(&four), 4);
    assert!(list.require([&four]).is_ok());
    let err = list.require([&four, &parse("e is:bot")]).unwrap_err();
    assert_eq!((err.status, err.code), (400, "too_many_bot_filters"));
  }

  #[test]
  fn queries_that_need_the_list() {
    for (q, n) in [
      ("猫 is:bot", 1),
      ("猫 -is:bot", 1),
      ("猫 OR (犬 -is:bots)", 1),
      ("猫 is:reply", 0),
      ("猫", 0),
    ] {
      assert_eq!(uses(&argus_query::parse(q).unwrap()), n, "{q}");
    }
  }

  fn bot(key: u8, flag: bool, at: u64) -> Event {
    let content = if flag {
      r#"{"name":"x","bot":true}"#
    } else {
      r#"{"name":"x"}"#
    };
    signed(content, 0, at, &[], [key; 32])
  }

  async fn seen(server: &Server, batch: u64) {
    tokio::time::timeout(Duration::from_secs(5), async {
      loop {
        server.views.poll_now().await;
        if server
          .views
          .selected()
          .is_ok_and(|view| view.batch == batch)
        {
          return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
      }
    })
    .await
    .unwrap();
  }

  fn listed(server: &Server) -> Vec<Pubkey> {
    let set = server.bots.bots.current();
    let mut keys: Vec<_> = (1..=9)
      .map(|n| signed("", 0, 1, &[], [n; 32]).pubkey)
      .filter(|key| set.contains(key))
      .collect();
    keys.sort_unstable();
    keys
  }

  fn keys(of: &[u8]) -> Vec<Pubkey> {
    let mut keys: Vec<_> = of
      .iter()
      .map(|n| signed("", 0, 1, &[], [*n; 32]).pubkey)
      .collect();
    keys.sort_unstable();
    keys
  }

  /// The first load reads the profiles with the word page by page; later steps read every new
  /// profile (more than a page), a profile without the flag removes its author, and a new store
  /// loads the whole list again.
  #[tokio::test]
  async fn steps_load_then_follow_new_profiles() {
    let server: Arc<Server> = test_server_with(crate::ServeConfig::default());
    let first = vec![
      (bot(1, true, 10), 2),
      (bot(2, true, 10), 3),
      (bot(3, true, 10), 4),
      (bot(4, false, 10), 5),
    ];
    fake(&server).publish(2, first.clone());
    seen(&server, 2).await;
    assert!(!server.bots.loaded());
    server.bots.step_by(&server, 2).await.unwrap();
    assert!(server.bots.loaded());
    assert_eq!(listed(&server), keys(&[1, 2, 3]));
    assert_eq!(server.metrics.bot_authors.get(), 3);
    // 1 drops the flag, 4 and 5 take it, 6 and 7 are new people: five new profiles, two pages+
    let mut next = first.clone();
    next.extend([
      (bot(1, false, 20), 6),
      (bot(4, true, 20), 7),
      (bot(6, false, 20), 8),
      (bot(5, true, 20), 9),
      (bot(7, false, 20), 10),
    ]);
    fake(&server).publish(3, next.clone());
    seen(&server, 3).await;
    server.bots.step_by(&server, 2).await.unwrap();
    assert_eq!(listed(&server), keys(&[2, 3, 4, 5]));
    // another store: the whole list again, from what it holds
    fake(&server).publish_store("other", 4, [(bot(8, true, 30), 2)]);
    seen(&server, 4).await;
    server.bots.step_by(&server, 2).await.unwrap();
    assert_eq!(listed(&server), keys(&[8]));
  }

  /// A failed full load is tried again later (not on every step); meanwhile new profiles still
  /// update the list; a failed first load leaves `is:bot` unavailable.
  #[tokio::test]
  async fn a_failed_load_backs_off_and_the_list_keeps_following() {
    let server: Arc<Server> = test_server_with(crate::ServeConfig::default());
    let first = vec![(bot(1, true, 10), 2)];
    fake(&server).publish(2, first.clone());
    seen(&server, 2).await;
    fake(&server).fail("profiles", || argus_os::Error::Unreachable);
    assert!(server.bots.step_by(&server, 10).await.is_err());
    assert!(!server.bots.loaded());
    // waiting to try again: nothing is read
    fake(&server).fail("profiles", || argus_os::Error::Unreachable);
    server.bots.step_by(&server, 10).await.unwrap();
    assert!(!server.bots.loaded());
    fake(&server).heal("profiles");
    server.bots.state.lock().await.retry_at = None;
    server.bots.step_by(&server, 10).await.unwrap();
    assert_eq!(listed(&server), keys(&[1]));
    // the hourly reload fails: new profiles are still read
    server.bots.state.lock().await.loaded_at = Some(Instant::now() - RELOAD);
    let mut next = first.clone();
    next.push((bot(2, true, 20), 3));
    fake(&server).publish(3, next);
    seen(&server, 3).await;
    fake(&server).fail("profiles", || argus_os::Error::Unreachable);
    assert!(server.bots.step_by(&server, 10).await.is_err());
    assert_eq!(listed(&server), keys(&[1, 2]));
    assert!(server.bots.state.lock().await.retry_at.is_some());
  }
}
