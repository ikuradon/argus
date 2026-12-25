//! Tests against a real OpenSearch 3.10.1 with analysis-sudachi and analysis-icu (the image of
//! deploy/opensearch). Ignored by default; run with
//! `ARGUS_OS_URL=http://127.0.0.1:9200 cargo test -p argus-os --test container -- --ignored`.
//! Without `ARGUS_OS_URL` an ignored run fails instead of passing silently. The tests create and
//! delete their own `argus-test-*` indexes and reset `argus-live` and `argus-mirror-state`, so use
//! an OpenSearch that nothing else uses.

use std::{
  collections::{BTreeMap, BTreeSet},
  time::Duration,
};

use argus_nostr::{Event, EventId, Filter, Pubkey, Sensitive, Signature};
use argus_os::{
  BulkOp, BulkOutcome, Client, Config, Context, Error, MirrorState, Sort, SourceState, document,
  leaf_id,
  mapping::{self, SENTINEL},
  search_body, translate,
};
use argus_query::Nip05;
use argus_rules::IndexedEvent;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// An event as the store holds it, with no source and no judgement.
fn indexed(event: &Event) -> IndexedEvent {
  IndexedEvent {
    event: event.clone(),
    sources: BTreeSet::new(),
    judge_version: 0,
    annotations: BTreeMap::new(),
  }
}
/// The tests that reset or delete the shared live index (`argus-live`) take this lock, so that they
/// do not reset it under each other when the tests run in parallel.
static LIVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn client() -> Client {
  let url = std::env::var("ARGUS_OS_URL")
    .expect("ARGUS_OS_URL must point at the test OpenSearch for the ignored container tests");
  Client::new(Config {
    url,
    timeout: Duration::from_secs(60),
    ..Config::default()
  })
  .unwrap()
}

#[derive(Deserialize)]
struct Vectors {
  version: u32,
  now: u64,
  nip05: BTreeMap<String, Pubkey>,
  docs: Vec<Doc>,
  cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Doc {
  key: String,
  content: String,
  kind: u16,
  created_at: u64,
  tags: Vec<Vec<String>>,
  #[serde(default)]
  seckey: Option<String>,
}

#[derive(Deserialize)]
struct Case {
  q: String,
  #[serde(default)]
  filter: Option<Value>,
  expect: BTreeSet<String>,
  note: String,
}

fn vectors() -> Vectors {
  let vectors: Vectors =
    serde_json::from_str(include_str!("../../../tests/os-vectors.json")).unwrap();
  assert_eq!(vectors.version, 1);
  vectors
}

fn event_id(key: &str) -> EventId {
  EventId::from_bytes(Sha256::digest(key.as_bytes()).into())
}

/// The event of a vector doc: id sha256(key), the author of `seckey` (default 01..01), sig zero
/// (the OpenSearch path never verifies signatures).
fn event(doc: &Doc) -> Event {
  let secret: [u8; 32] = match &doc.seckey {
    Some(key) => hex::decode(key).unwrap().try_into().unwrap(),
    None => [1; 32],
  };
  let secp = secp256k1::Secp256k1::new();
  let key = secp256k1::Keypair::from_secret_key(
    &secp,
    &secp256k1::SecretKey::from_byte_array(secret).unwrap(),
  );
  Event {
    id: event_id(&doc.key),
    pubkey: Pubkey::from_bytes(key.x_only_public_key().0.serialize()),
    created_at: doc.created_at,
    kind: doc.kind,
    tags: doc.tags.clone(),
    content: Sensitive::new(doc.content.clone()),
    sig: Signature::from_bytes([0; 64]),
  }
}

fn keys(vectors: &Vectors) -> BTreeMap<Nip05, Pubkey> {
  vectors
    .nip05
    .iter()
    .map(|(id, key)| {
      let (name, domain) = id.split_once('@').unwrap();
      (
        Nip05 {
          name: name.into(),
          domain: domain.into(),
        },
        *key,
      )
    })
    .collect()
}

/// A fresh event index named `argus-test-{name}` holding the vector events.
async fn vector_index(client: &Client, name: &str, vectors: &Vectors) -> String {
  let index = format!("argus-test-{name}");
  client.delete_index(&index).await.unwrap();
  client.ensure_events_index(&index).await.unwrap();
  let ops: Vec<_> = vectors
    .docs
    .iter()
    .enumerate()
    .map(|(seq, vector)| {
      let event = event(vector);
      BulkOp::Index {
        id: event.id,
        version: seq as u64 + 1,
        document: document(&indexed(&event), seq as u64 + 1, seq as u64 + 1).unwrap(),
      }
    })
    .collect();
  let items = client.bulk(&index, &ops).await.unwrap();
  assert!(
    items.iter().all(|item| item.outcome == BulkOutcome::Done),
    "{items:?}"
  );
  client.refresh(&index).await.unwrap();
  index
}

fn names(vectors: &Vectors) -> BTreeMap<EventId, String> {
  vectors
    .docs
    .iter()
    .map(|vector| (event_id(&vector.key), vector.key.clone()))
    .collect()
}

#[tokio::test]
#[ignore = "needs ARGUS_OS_URL"]
async fn search_vectors_pass_through_the_rust_translation() {
  let client = client();
  let vectors = vectors();
  let index = vector_index(&client, "search", &vectors).await;
  let names = names(&vectors);
  let keys = keys(&vectors);
  let context = Context {
    now: vectors.now,
    keys: &keys,
    following: &argus_os::NO_FOLLOWING,
    bots: &argus_os::NO_BOTS,
    similar: None,
  };
  let mut failures = Vec::new();
  for case in &vectors.cases {
    let query = argus_query::parse(&case.q).unwrap();
    let filter = match &case.filter {
      Some(filter) => Filter::from_json(filter.to_string().as_bytes(), 65_536).unwrap(),
      None => Filter::default(),
    };
    let translation = translate(&query, &filter, &context, None).unwrap();
    assert_eq!(
      client
        .find_empty_leaf_in(&index, &translation.leaves)
        .await
        .unwrap(),
      None,
      "{}",
      case.q
    );
    for sort in [Sort::Newest, Sort::Relevance] {
      let body = search_body(&translation, sort, 100, None, None);
      let response = client.search(Some(&index), &body).await.unwrap();
      let got: BTreeSet<String> = response
        .hits
        .iter()
        .map(|hit| names[&hit.id].clone())
        .collect();
      if got != case.expect {
        failures.push(format!(
          "{:?} {sort:?}: got {got:?}, expected {:?} ({})",
          case.q, case.expect, case.note
        ));
      }
    }
  }
  client.delete_index(&index).await.unwrap();
  assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Symbols NFKC expands into several characters (F1). As raw content the `nfkc_cf` char filter
/// gave `cjk_bigram` zero-width tokens, offsets went backwards in `content.gram` and OpenSearch
/// rejected the whole document; as [`document`] builds it (NFKC) every content field indexes.
#[tokio::test]
#[ignore = "needs ARGUS_OS_URL"]
async fn symbols_nfkc_expands_index_once_content_is_nfkc() {
  let client = client();
  let index = "argus-test-expand";
  client.delete_index(index).await.unwrap();
  client.ensure_events_index(index).await.unwrap();
  let block = |range: std::ops::Range<u32>, between: &str| -> String {
    range
      .filter_map(char::from_u32)
      .map(|c| format!("{c}{between}"))
      .collect()
  };
  let mut texts = vec![
    "㋀㋁㋂".to_owned(),
    "x㋀ß㋁日本ẞ語İ月ŉ㋂".to_owned(),
    "日本㈱です。㍻元年の㌔メートル走".to_owned(),
  ];
  // Enclosed CJK and the CJK compatibility block, run together and between CJK characters.
  for range in [0x3200..0x3300, 0x3300..0x3400] {
    texts.push(block(range.clone(), ""));
    texts.push(block(range, "日本"));
  }
  let doc = |key: String, content: String| {
    event(&Doc {
      key,
      content,
      kind: 1,
      created_at: 1_768_000_000,
      tags: vec![],
      seckey: None,
    })
  };
  let ops: Vec<_> = texts
    .iter()
    .enumerate()
    .map(|(n, text)| BulkOp::Index {
      id: doc(format!("expand-{n}"), text.clone()).id,
      version: 1,
      document: document(&indexed(&doc(format!("expand-{n}"), text.clone())), 1, 1).unwrap(),
    })
    .collect();
  let items = client.bulk(index, &ops).await.unwrap();
  assert!(
    items.iter().all(|item| item.outcome == BulkOutcome::Done),
    "{items:?}"
  );
  // The raw content of that event still fails, so the test above guards the fix.
  let raw = doc("expand-raw".into(), "㋀㋁㋂".into());
  let mut document = document(&indexed(&raw), 1, 1).unwrap();
  document["content"] = json!("㋀㋁㋂");
  let items = client
    .bulk(
      index,
      &[BulkOp::Index {
        id: raw.id,
        version: 1,
        document,
      }],
    )
    .await
    .unwrap();
  assert!(
    matches!(&items[0].outcome, BulkOutcome::Rejected(reason) if reason.contains("offsets")),
    "{items:?}"
  );
  client.delete_index(index).await.unwrap();
}

#[tokio::test]
#[ignore = "needs ARGUS_OS_URL"]
async fn empty_leaves_origin_bound_sorts_and_paging() {
  let client = client();
  let vectors = vectors();
  let index = vector_index(&client, "paging", &vectors).await;
  let names = names(&vectors);
  let keys = keys(&vectors);
  let context = Context {
    now: vectors.now,
    keys: &keys,
    following: &argus_os::NO_FOLLOWING,
    bots: &argus_os::NO_BOTS,
    similar: None,
  };
  // Leaves that analyse to nothing on both sides are the empty-word error; one side is enough.
  for (text, empty) in [
    ("\u{fe0f}", true),
    ("\u{fe0e}\u{fe0f}", true),
    ("、", false),
    ("猫", false),
    ("(", false),
  ] {
    let query = argus_query::parse(&format!("\"{text}\"")).unwrap();
    let translation = translate(&query, &Filter::default(), &context, None).unwrap();
    let found = client
      .find_empty_leaf_in(&index, &translation.leaves)
      .await
      .unwrap();
    assert_eq!(found.is_some(), empty, "{text}");
  }
  // origin_seq <= P: the vector events were indexed with origin_seq 1..=n in file order.
  let query = argus_query::parse("猫").unwrap();
  let position = vectors.docs.iter().position(|doc| doc.key == "a2").unwrap() as u64 + 1;
  let translation = translate(&query, &Filter::default(), &context, Some(position)).unwrap();
  let response = client
    .search(
      Some(&index),
      &search_body(&translation, Sort::Newest, 100, None, None),
    )
    .await
    .unwrap();
  let got: BTreeSet<_> = response.hits.iter().map(|hit| &names[&hit.id]).collect();
  assert_eq!(got, BTreeSet::from([&"a1".to_owned(), &"a2".to_owned()]));
  // Newest order and search_after paging one hit at a time.
  let translation = translate(&query, &Filter::default(), &context, None).unwrap();
  let full = client
    .search(
      Some(&index),
      &search_body(&translation, Sort::Newest, 100, None, None),
    )
    .await
    .unwrap();
  let order: Vec<_> = full
    .hits
    .iter()
    .map(|hit| names[&hit.id].as_str())
    .collect();
  // a1 and a5 share created_at; the id (sha256 of the name) breaks the tie, ascending.
  assert!(event_id("a5") < event_id("a1"));
  assert_eq!(order, ["a3", "a5", "a1", "a2"]);
  let mut after = None;
  let mut paged = Vec::new();
  loop {
    let page = client
      .search(
        Some(&index),
        &search_body(&translation, Sort::Newest, 1, after.as_ref(), None),
      )
      .await
      .unwrap();
    let Some(hit) = page.hits.first() else { break };
    paged.push(names[&hit.id].as_str());
    after = Some(hit.key);
  }
  assert_eq!(paged, order);
  // Relevance paging through a PIT; a closed PIT is the cursor_expired error.
  let pit = client
    .open_pit(&index, Duration::from_secs(120))
    .await
    .unwrap();
  let all = client
    .search(
      None,
      &search_body(&translation, Sort::Relevance, 100, None, Some(&pit)),
    )
    .await
    .unwrap();
  assert_eq!(all.hits.len(), 4);
  assert!(all.hits.iter().all(|hit| hit.key.score.is_some()));
  let mut after = None;
  let mut paged = Vec::new();
  let mut pit_id = pit.clone();
  loop {
    let page = client
      .search(
        None,
        &search_body(
          &translation,
          Sort::Relevance,
          1,
          after.as_ref(),
          Some(&pit_id),
        ),
      )
      .await
      .unwrap();
    if let Some(id) = page.pit_id {
      pit_id.id = id;
    }
    let Some(hit) = page.hits.first() else { break };
    paged.push(hit.id);
    after = Some(hit.key);
  }
  assert_eq!(paged, all.hits.iter().map(|hit| hit.id).collect::<Vec<_>>());
  client.close_pit(&pit_id).await.unwrap();
  client.close_pit(&pit_id).await.unwrap();
  let error = client
    .search(
      None,
      &search_body(&translation, Sort::Relevance, 1, None, Some(&pit_id)),
    )
    .await
    .unwrap_err();
  assert!(error.is_pit_missing(), "{error:?}");
  client.delete_index(&index).await.unwrap();
}

#[tokio::test]
#[ignore = "needs ARGUS_OS_URL"]
async fn bulk_versions_alias_state_and_id_scan() {
  let client = client();
  let first = "argus-test-alias-v1";
  let second = "argus-test-alias-v2";
  for index in [first, second] {
    client.delete_index(index).await.unwrap();
  }
  let uuid = client.ensure_events_index(first).await.unwrap();
  // Idempotent: the same index and uuid.
  assert_eq!(client.ensure_events_index(first).await.unwrap(), uuid);
  assert_eq!(
    client.mapping_version(first).await.unwrap(),
    Some(mapping::MAPPING_VERSION)
  );
  // An index without the version (the state index has no _meta), and a missing one.
  client.ensure_state_index().await.unwrap();
  assert_eq!(
    client.mapping_version(mapping::STATE_INDEX).await.unwrap(),
    None
  );
  assert!(client.mapping_version(second).await.is_err());
  let event = |byte: u8, content: &str| Event {
    id: EventId::from_bytes([byte; 32]),
    pubkey: Pubkey::from_bytes([1; 32]),
    created_at: 1_768_000_000 + u64::from(byte),
    kind: 1,
    tags: vec![],
    content: Sensitive::new(content.into()),
    sig: Signature::from_bytes([0; 64]),
  };
  let index = |byte, seq, content| {
    let event = event(byte, content);
    BulkOp::Index {
      id: event.id,
      version: seq,
      document: document(&indexed(&event), seq, seq).unwrap(),
    }
  };
  // Max-size content goes through Sudachi and the gram/sym analyzers.
  let long = "猫と犬。".repeat(16_000) + &"x".repeat(40_000);
  let items = client
    .bulk(
      first,
      &[index(1, 5, "one"), index(2, 6, "two"), index(3, 7, &long)],
    )
    .await
    .unwrap();
  assert!(
    items.iter().all(|item| item.outcome == BulkOutcome::Done),
    "{items:?}"
  );
  // `_source` keeps the original and what the store knows of it, not the analysed fields.
  let kept = client
    .get_document(first, EventId::from_bytes([1; 32]))
    .await
    .unwrap()
    .unwrap();
  let mut keys: Vec<_> = kept.as_object().unwrap().keys().cloned().collect();
  keys.sort();
  assert_eq!(keys, ["event", "judge", "origin_seq", "seq", "sources"]);
  assert_eq!(
    serde_json::from_value::<Event>(kept["event"].clone()).unwrap(),
    event(1, "one")
  );
  // Sources, annotations and scores are taken; the scores can be searched.
  let scored = event(5, "scored");
  let mut stored = indexed(&scored);
  stored.sources = ["relay-b", "relay-a"]
    .into_iter()
    .map(|name| Sensitive::new(name.to_owned()))
    .collect();
  stored.judge_version = 3;
  stored.annotations = serde_json::from_value(json!({"lang": "ja", "n": 1.5})).unwrap();
  let mut scored_document = document(&stored, 8, 8).unwrap();
  scored_document["spam"] = json!(80);
  scored_document["nsfw"] = json!(0);
  scored_document["ml"] = json!("laya-1");
  let items = client
    .bulk(
      first,
      &[BulkOp::Index {
        id: scored.id,
        version: 8,
        document: scored_document,
      }],
    )
    .await
    .unwrap();
  assert_eq!(items[0].outcome, BulkOutcome::Done, "{items:?}");
  client.refresh(first).await.unwrap();
  let kept = client
    .get_document(first, scored.id)
    .await
    .unwrap()
    .unwrap();
  assert_eq!(kept["sources"], json!(["relay-a", "relay-b"]));
  assert_eq!(
    kept["judge"],
    json!({"version": 3, "annotations": {"lang": "ja", "n": 1.5}})
  );
  assert_eq!(
    (&kept["spam"], &kept["nsfw"], &kept["ml"]),
    (&json!(80), &json!(0), &json!("laya-1"))
  );
  let count = async |query: Value| client.count(first, &query).await;
  assert_eq!(
    count(json!({"range": {"spam": {"gte": 80}}}))
      .await
      .unwrap(),
    1
  );
  assert_eq!(count(json!({"term": {"ml": "laya-1"}})).await.unwrap(), 1);
  assert_eq!(
    count(json!({"bool": {"must_not": {"exists": {"field": "spam"}}}}))
      .await
      .unwrap(),
    3
  );
  // A score outside a byte is refused.
  let mut wrong = document(&indexed(&event(6, "wrong")), 9, 9).unwrap();
  wrong["spam"] = json!(300);
  let items = client
    .bulk(
      first,
      &[BulkOp::Index {
        id: EventId::from_bytes([6; 32]),
        version: 9,
        document: wrong,
      }],
    )
    .await
    .unwrap();
  assert!(
    matches!(items[0].outcome, BulkOutcome::Rejected(_)),
    "{items:?}"
  );
  client
    .bulk(
      first,
      &[BulkOp::Delete {
        id: scored.id,
        version: 8,
      }],
    )
    .await
    .unwrap();
  // Older or equal versions conflict; a pure-deletion generation at the same max_seq deletes.
  let items = client
    .bulk(
      first,
      &[
        index(1, 5, "one again"),
        index(2, 4, "older"),
        BulkOp::Delete {
          id: EventId::from_bytes([3; 32]),
          version: 7,
        },
        BulkOp::Delete {
          id: EventId::from_bytes([9; 32]),
          version: 7,
        },
      ],
    )
    .await
    .unwrap();
  let outcomes: Vec<_> = items.iter().map(|item| item.outcome.clone()).collect();
  assert_eq!(
    outcomes,
    [
      BulkOutcome::VersionConflict,
      BulkOutcome::VersionConflict,
      BulkOutcome::Done,
      BulkOutcome::NotFound
    ]
  );
  // A permanent per-item rejection is surfaced, not a request error.
  let items = client
    .bulk(
      first,
      &[BulkOp::Index {
        id: EventId::from_bytes([4; 32]),
        version: 1,
        document: json!({"unknown_field": 1}),
      }],
    )
    .await
    .unwrap();
  assert!(
    matches!(items[0].outcome, BulkOutcome::Rejected(_)),
    "{items:?}"
  );
  client.refresh(first).await.unwrap();
  let mut ids = Vec::new();
  let mut after = None;
  loop {
    let page = client.scan_ids(first, after.as_ref(), 1).await.unwrap();
    let Some(last) = page.last().copied() else {
      break;
    };
    ids.extend(page);
    after = Some(last);
  }
  assert_eq!(
    ids,
    [EventId::from_bytes([1; 32]), EventId::from_bytes([2; 32])]
  );
  // Alias swap: the alias names one index at a time.
  client.ensure_events_index(second).await.unwrap();
  let previous = client.alias_target().await.unwrap();
  client.swap_alias(first).await.unwrap();
  assert_eq!(client.alias_target().await.unwrap().as_deref(), Some(first));
  assert_eq!(
    client.index_uuid(mapping::EVENTS_ALIAS).await.unwrap(),
    Some(uuid.clone())
  );
  assert_eq!(
    client.mapping_version(mapping::EVENTS_ALIAS).await.unwrap(),
    Some(mapping::MAPPING_VERSION)
  );
  client.swap_alias(second).await.unwrap();
  // Refresh off for a backfill and back on; a missing index is an error.
  client.set_refresh_interval(second, "-1").await.unwrap();
  client.set_refresh_interval(second, "1s").await.unwrap();
  assert!(matches!(
    client
      .set_refresh_interval("argus-test-missing", "1s")
      .await,
    Err(Error::Status { status: 404, .. })
  ));
  assert_eq!(
    client.alias_target().await.unwrap().as_deref(),
    Some(second)
  );
  // State: created explicitly on first write (auto_create_index is off in production).
  client.delete_index(mapping::STATE_INDEX).await.unwrap();
  assert_eq!(client.get_state().await.unwrap(), None);
  let state = MirrorState {
    store_id: "store".into(),
    index_uuid: uuid,
    generation: 3,
    max_seq: 7,
    updated_at: 1_768_446_000,
  };
  client.put_state(&state).await.unwrap();
  assert_eq!(client.get_state().await.unwrap(), Some(state.clone()));
  // A state index an older release made has no `source_max_seq`: the first write of the source
  // document adds the field, and neither document touches the other.
  client.delete_index(mapping::STATE_INDEX).await.unwrap();
  let mut legacy = mapping::state_index_body();
  legacy["mappings"]["properties"]
    .as_object_mut()
    .unwrap()
    .remove("source_max_seq");
  client
    .create_index(mapping::STATE_INDEX, legacy)
    .await
    .unwrap();
  client.put_state(&state).await.unwrap();
  assert_eq!(client.get_source().await.unwrap(), None);
  let source = SourceState {
    store_id: "store".into(),
    source_max_seq: 9,
    updated_at: 1_768_446_001,
  };
  client.put_source(&source).await.unwrap();
  assert_eq!(client.get_source().await.unwrap(), Some(source.clone()));
  assert_eq!(client.get_state().await.unwrap(), Some(state.clone()));
  let newer = MirrorState {
    max_seq: 9,
    ..state
  };
  client.put_state(&newer).await.unwrap();
  assert_eq!(client.get_source().await.unwrap(), Some(source));
  assert_eq!(client.get_state().await.unwrap(), Some(newer));
  // Creating it again is a no-op, mapping included.
  client.ensure_state_index().await.unwrap();
  client.delete_index(mapping::STATE_INDEX).await.unwrap();
  match previous {
    Some(previous) => client.swap_alias(&previous).await.unwrap(),
    None => {
      // Leave no test alias behind.
      client.delete_index(second).await.unwrap();
    }
  }
  for index in [first, second] {
    client.delete_index(index).await.unwrap();
  }
  assert!(matches!(
    client.refresh("argus-test-missing").await,
    Err(Error::Status { status: 404, .. })
  ));
}

#[tokio::test]
#[ignore = "needs ARGUS_OS_URL"]
async fn percolator_leaves_follow_the_search_rules() {
  let _live = LIVE.lock().await;
  let client = client();
  let vectors = vectors();
  let ours = client.reset_live().await.unwrap();
  // Every distinct text leaf of the single-leaf vectors (words, quotes, proximity, prefixes).
  let leaves: BTreeMap<_, _> = vectors
    .cases
    .iter()
    .filter(|case| case.filter.is_none())
    .filter_map(|case| {
      let query = argus_query::parse(&case.q).ok()?;
      let keys = BTreeMap::new();
      let context = Context {
        now: vectors.now,
        keys: &keys,
        following: &argus_os::NO_FOLLOWING,
        bots: &argus_os::NO_BOTS,
        similar: None,
      };
      let translation = translate(&query, &Filter::default(), &context, None).ok()?;
      match translation.leaves.as_slice() {
        [leaf] if canonical_leaf(leaf, &case.q) => {
          Some((leaf.id(), (leaf.clone(), case.expect.clone())))
        }
        _ => None,
      }
    })
    .collect();
  assert!(leaves.len() >= 20, "{}", leaves.len());
  let registered: Vec<_> = leaves
    .iter()
    .map(|(id, (leaf, _))| (id.clone(), leaf.stored_query()))
    .collect();
  client.put_leaves(&registered).await.unwrap();
  let events: Vec<_> = vectors.docs.iter().map(event).collect();
  let documents: Vec<_> = events
    .iter()
    // Serve percolates content only (argus-live maps nothing else).
    .map(argus_os::percolate_document)
    .collect();
  let result = client
    .percolate(&documents, registered.len(), &ours.sentinel)
    .await
    .unwrap();
  let mut failures = Vec::new();
  // The percolator matches text only; the live path drops expired events in Rust.
  let live = |slot: usize| argus_rules::expiration(&events[slot]).is_none_or(|at| at > vectors.now);
  for (id, (leaf, expect)) in &leaves {
    let text = &leaf.text;
    let got: BTreeSet<String> = result
      .matches
      .get(id)
      .into_iter()
      .flatten()
      .filter(|&&slot| live(slot))
      .map(|&slot| vectors.docs[slot].key.clone())
      .collect();
    if &got != expect {
      failures.push(format!("{text:?}: got {got:?}, expected {expect:?}"));
    }
  }
  assert!(failures.is_empty(), "{}", failures.join("\n"));
  // Paging: one hit per page still returns every match and the sentinel.
  let small = client.percolate(&documents[..1], 0, &ours.sentinel).await;
  assert!(small.is_ok(), "{small:?}");
  // Deleting a leaf removes it; losing the index loses the sentinel.
  let (first, _) = registered.first().unwrap();
  client
    .delete_leaves(std::slice::from_ref(first))
    .await
    .unwrap();
  client
    .delete_leaves(std::slice::from_ref(first))
    .await
    .unwrap();
  let result = client
    .percolate(&documents, registered.len(), &ours.sentinel)
    .await
    .unwrap();
  assert!(!result.matches.contains_key(first));
  assert!(ours.sentinel.starts_with(SENTINEL));
  assert_eq!(leaf_id("x"), leaf_id("x"));
  // A reset by anyone else: a new sentinel, ours is missing.
  let other = client.reset_live().await.unwrap();
  assert_ne!(other.sentinel, ours.sentinel);
  let lost = client.percolate(&documents, 0, &ours.sentinel).await;
  assert!(matches!(lost, Err(Error::SentinelMissing)), "{lost:?}");
  // Their sentinel is fine for them; a foreign sentinel is skipped, not counted as a leaf.
  client
    .put_leaves(&[(leaf_id("猫"), stored_leaf("猫", None))])
    .await
    .unwrap();
  let theirs = client
    .percolate(&documents, 1, &other.sentinel)
    .await
    .unwrap();
  assert!(theirs.matches.keys().all(|id| id == &leaf_id("猫")));
  // Our sentinel deleted.
  client
    .delete_leaves(&[argus_os::LeafId(other.sentinel.clone())])
    .await
    .unwrap();
  let lost = client.percolate(&documents, 1, &other.sentinel).await;
  assert!(
    lost.as_ref().is_err_and(Error::is_live_index_lost),
    "{lost:?}"
  );
  // The index deleted: percolate and put_leaves say lost.
  client.delete_index(mapping::LIVE_INDEX).await.unwrap();
  let lost = client.percolate(&documents, 1, &other.sentinel).await;
  assert!(
    lost.as_ref().is_err_and(Error::is_live_index_lost),
    "{lost:?}"
  );
  let lost = client
    .put_leaves(&[(leaf_id("猫"), stored_leaf("猫", None))])
    .await;
  assert!(
    lost.as_ref().is_err_and(Error::is_live_index_lost),
    "{lost:?}"
  );
  // An index of that name without the percolator field.
  client
    .ensure_events_index(mapping::LIVE_INDEX)
    .await
    .unwrap();
  let lost = client.percolate(&documents, 1, &other.sentinel).await;
  assert!(
    lost.as_ref().is_err_and(Error::is_live_index_lost),
    "{lost:?}"
  );
  client.delete_index(mapping::LIVE_INDEX).await.unwrap();

  // A percolate its client gave up on keeps running in OpenSearch (closing the connection cancels
  // it, but the analysis of its documents runs to the end): percolates_running counts it until it
  // ends.
  let live = client.reset_live().await.unwrap();
  let big: String = "!?#$%&*+=~^|<>@".chars().cycle().take(60 * 1024).collect();
  let heavy: Vec<_> = (0..32)
    .map(|i| json!({"content": format!("{i} {big}")}))
    .collect();
  let impatient = Client::new(Config {
    url: std::env::var("ARGUS_OS_URL").unwrap(),
    timeout: Duration::from_millis(300),
    ..Config::default()
  })
  .unwrap();
  let gave_up = impatient.percolate(&heavy, 0, &live.sentinel).await;
  assert!(matches!(gave_up, Err(Error::Timeout)), "{gave_up:?}");
  assert!(client.percolates_running().await.unwrap() >= 1);
  let started = std::time::Instant::now();
  while client.percolates_running().await.unwrap() > 0 {
    assert!(started.elapsed() < Duration::from_secs(120), "never ended");
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  client.delete_index(mapping::LIVE_INDEX).await.unwrap();
}

/// Kind 3 (a follow list, indexed as a minimal document) is never a search result,
/// and the `terms pubkey` query of a follow set finds the posts of its keys. The minimal kind 3
/// document fits the strict mapping.
#[tokio::test]
#[ignore = "needs ARGUS_OS_URL"]
async fn follow_lists_are_never_results_and_author_sets_search() {
  let client = client();
  let index = "argus-test-follow";
  client.delete_index(index).await.unwrap();
  client.ensure_events_index(index).await.unwrap();
  let doc = |key: &str, kind: u16, seckey: Option<&str>| Doc {
    key: key.into(),
    content: "猫".into(),
    kind,
    created_at: 1_765_000_000,
    tags: vec![],
    seckey: seckey.map(Into::into),
  };
  let post = event(&doc("follow-post", 1, None));
  let other = event(&doc("follow-other", 1, Some(&"02".repeat(32))));
  let mut list = event(&doc("follow-list", 3, None));
  list.content = Sensitive::new(String::new());
  list.tags = vec![vec!["p".into(), other.pubkey.to_hex()]];
  let ops = vec![
    BulkOp::Index {
      id: post.id,
      version: 1,
      document: document(&indexed(&post), 1, 1).unwrap(),
    },
    BulkOp::Index {
      id: other.id,
      version: 2,
      document: document(&indexed(&other), 2, 2).unwrap(),
    },
    BulkOp::Index {
      id: list.id,
      version: 3,
      document: document(&indexed(&list), 3, 3).unwrap(),
    },
  ];
  let items = client.bulk(index, &ops).await.unwrap();
  assert!(
    items.iter().all(|item| item.outcome == BulkOutcome::Done),
    "{items:?}"
  );
  client.refresh(index).await.unwrap();
  // The document is there: a query without the exclusion finds it.
  assert_eq!(
    client
      .count(index, &json!({"term": {"kind": 3}}))
      .await
      .unwrap(),
    1
  );
  let keys = BTreeMap::new();
  let context = Context {
    now: 1_765_000_100,
    keys: &keys,
    following: &argus_os::NO_FOLLOWING,
    bots: &argus_os::NO_BOTS,
    similar: None,
  };
  let author = list.pubkey.to_hex();
  for (q, filter, expected) in [
    ("kind:3", json!({}), vec![]),
    ("kind:1 OR kind:3", json!({}), vec![post.id, other.id]),
    ("since:2025-01-01", json!({}), vec![post.id, other.id]),
    ("-kind:7 since:2025-01-01", json!({"kinds": [3]}), vec![]),
    (
      "since:2025-01-01",
      json!({"authors": [author]}),
      vec![post.id],
    ),
  ] {
    let query = argus_query::parse(q).unwrap();
    let filter = Filter::from_json(filter.to_string().as_bytes(), 65_536).unwrap();
    let translation = translate(&query, &filter, &context, None).unwrap();
    let response = client
      .search(
        Some(index),
        &search_body(&translation, Sort::Newest, 100, None, None),
      )
      .await
      .unwrap();
    let got: BTreeSet<_> = response.hits.iter().map(|hit| hit.id).collect();
    assert_eq!(got, expected.into_iter().collect(), "{q}");
    assert_eq!(
      client.count(index, &translation.query).await.unwrap(),
      got.len() as u64,
      "{q}"
    );
  }
  // The author set of the follow list: its posts, never the list itself.
  for (set, expected) in [
    (argus_os::PubkeySet::new([other.pubkey]), vec![other.id]),
    (
      argus_os::PubkeySet::new([other.pubkey, list.pubkey]),
      vec![post.id, other.id],
    ),
    (argus_os::PubkeySet::new([]), vec![]),
  ] {
    let query = json!({"bool": {
      "filter": [set.query()],
      "must_not": [{"terms": {"kind": argus_os::HIDDEN_KINDS}}],
    }});
    let response = client
      .search(
        Some(index),
        &json!({
          "query": query,
          "size": 10,
          "sort": [{"created_at": {"order": "desc"}}, {"id": {"order": "asc"}}],
          "_source": ["event", "origin_seq"],
        }),
      )
      .await
      .unwrap();
    let got: BTreeSet<_> = response.hits.iter().map(|hit| hit.id).collect();
    assert_eq!(got, expected.into_iter().collect());
  }
  client.delete_index(index).await.unwrap();
}

/// Grammar 5 on the real analysis: `is:reply` (`exists` on a keyword without doc values),
/// `thread:`, relative and instant times, and `"A B"~N` (intervals on `content.uni` since grammar
/// 6, where N counts CJK characters and other words between the parts in any order), in search and
/// in the percolator.
#[tokio::test]
#[ignore = "needs ARGUS_OS_URL"]
async fn reaction_counts_filter_and_order() {
  let client = client();
  let index = "argus-test-reactions";
  client.delete_index(index).await.unwrap();
  client.ensure_events_index(index).await.unwrap();
  let now = 1_765_000_000;
  // Hours old, and the steps of likes, reposts, zaps and replies.
  let posts = [
    ("none", 1, [0, 0, 0, 0]),
    ("few", 2, [2, 0, 0, 1]),
    ("old", 200, [100, 10, 5, 10]),
    ("many", 5, [50, 10, 0, 5]),
    ("disliked-by-nobody", 3, [0, 0, 0, 0]),
  ];
  let events = posts.map(|(key, hours, _)| {
    event(&Doc {
      key: key.into(),
      content: "reacted".into(),
      kind: 1,
      created_at: now - hours * 3600,
      tags: vec![],
      seckey: None,
    })
  });
  let ops: Vec<_> = events
    .iter()
    .zip(posts)
    .zip(1..)
    .map(|((event, (_, _, steps)), seq)| BulkOp::Index {
      id: event.id,
      version: seq,
      document: argus_os::scored_document(&indexed(event), seq, seq, None, None, steps).unwrap(),
    })
    .collect();
  let items = client.bulk(index, &ops).await.unwrap();
  assert!(
    items.iter().all(|item| item.outcome == BulkOutcome::Done),
    "{items:?}"
  );
  client.refresh(index).await.unwrap();
  let keys = BTreeMap::new();
  let context = Context {
    now,
    keys: &keys,
    following: &argus_os::NO_FOLLOWING,
    bots: &argus_os::NO_BOTS,
    similar: None,
  };
  let name = |id: EventId| posts[events.iter().position(|event| event.id == id).unwrap()].0;
  for (q, sort, expected) in [
    ("likes:>=50", Sort::Newest, vec!["many", "old"]),
    (
      "reacted likes:<50",
      Sort::Newest,
      vec!["none", "few", "disliked-by-nobody"],
    ),
    ("replies:>=1 zaps:<1", Sort::Newest, vec!["few", "many"]),
    (
      "reacted -likes:>=1",
      Sort::Newest,
      vec!["none", "disliked-by-nobody"],
    ),
    (
      "reacted",
      Sort::Top,
      vec!["old", "many", "few", "none", "disliked-by-nobody"],
    ),
    (
      "reacted",
      Sort::Hot,
      vec!["many", "few", "none", "disliked-by-nobody", "old"],
    ),
  ] {
    let query = argus_query::parse(q).unwrap();
    let translation = translate(&query, &Filter::default(), &context, None).unwrap();
    // In pages of two, by the sort key.
    let mut found = Vec::new();
    let mut after = None;
    loop {
      let body = search_body(&translation, sort, 2, after.as_ref(), None);
      let hits = client.search(Some(index), &body).await.unwrap().hits;
      after = hits.last().map(|hit| hit.key);
      found.extend(hits.iter().map(|hit| name(hit.id)));
      if hits.len() < 2 {
        break;
      }
    }
    assert_eq!(found, expected, "{q} {sort:?}");
  }
  client.delete_index(index).await.unwrap();
}

#[tokio::test]
#[ignore = "needs ARGUS_OS_URL"]
async fn grammar_5_predicates_search_and_percolate() {
  let _live = LIVE.lock().await;
  let client = client();
  let index = "argus-test-grammar5";
  client.delete_index(index).await.unwrap();
  client.ensure_events_index(index).await.unwrap();
  let now = 1_765_000_000;
  let doc = |key: &str, content: &str, kind: u16, created_at: u64, tags: Vec<Vec<String>>| Doc {
    key: key.into(),
    content: content.into(),
    kind,
    created_at,
    tags,
    seckey: None,
  };
  let root = event(&doc("g5-root", "東京タワー", 1, now - 86_400, vec![]));
  let root_hex = root.id.to_hex();
  let e = |marker: &str| {
    vec![
      "e".to_string(),
      root_hex.clone(),
      String::new(),
      marker.into(),
    ]
  };
  let events = [
    root.clone(),
    event(&doc(
      "g5-reply",
      "東京のタワー",
      1,
      now - 3_600,
      vec![e("root")],
    )),
    event(&doc(
      "g5-mention",
      "東京の高いタワー",
      1,
      now - 600,
      vec![e("mention")],
    )),
    event(&doc(
      "g5-comment",
      "nostr is a relay",
      1111,
      now - 60,
      vec![
        vec!["E".into(), root_hex.clone()],
        vec!["e".into(), root_hex.clone()],
      ],
    )),
    event(&doc(
      "g5-channel",
      "relay nostr",
      42,
      now - 30,
      vec![e("root")],
    )),
  ];
  let name: BTreeMap<EventId, &str> = events
    .iter()
    .zip(["root", "reply", "mention", "comment", "channel"])
    .map(|(event, name)| (event.id, name))
    .collect();
  let ops: Vec<_> = events
    .iter()
    .enumerate()
    .map(|(i, event)| BulkOp::Index {
      id: event.id,
      version: i as u64 + 1,
      document: document(&indexed(event), i as u64 + 1, i as u64 + 1).unwrap(),
    })
    .collect();
  let items = client.bulk(index, &ops).await.unwrap();
  assert!(
    items.iter().all(|item| item.outcome == BulkOutcome::Done),
    "{items:?}"
  );
  client.refresh(index).await.unwrap();
  let keys = BTreeMap::new();
  let context = Context {
    now,
    keys: &keys,
    following: &argus_os::NO_FOLLOWING,
    bots: &argus_os::NO_BOTS,
    similar: None,
  };
  // 1_765_000_000 is 2025-12-06T05:46:40Z
  for (q, expected) in [
    ("is:reply", vec!["reply", "comment"]),
    ("-is:reply kind:1", vec!["root", "mention"]),
    (
      &*format!("thread:{root_hex}"),
      vec!["root", "reply", "comment", "channel"],
    ),
    ("since:-2h", vec!["reply", "mention", "comment", "channel"]),
    ("until:-1h", vec!["root", "reply"]),
    ("since:-15m until:-1m", vec!["mention", "comment"]),
    ("since:2025-12-06T05:45:40Z", vec!["comment", "channel"]),
    (
      "until:2025-12-06T14:36:40+09:00",
      vec!["root", "reply", "mention"],
    ),
    ("\"東京 タワー\"", vec![]),
    ("\"東京 タワー\"~1", vec!["root", "reply"]),
    ("\"東京 タワー\"~2", vec!["root", "reply"]),
    ("\"東京 タワー\"~3", vec!["root", "reply", "mention"]),
    // grammar 6: the parts in any order (`relay nostr` has none between them)
    ("\"nostr relay\"~1", vec!["channel"]),
    ("\"nostr relay\"~2", vec!["comment", "channel"]),
  ] {
    let query = argus_query::parse(q).unwrap();
    let translation = translate(&query, &Filter::default(), &context, None).unwrap();
    assert_eq!(
      client
        .find_empty_leaf_in(index, &translation.leaves)
        .await
        .unwrap(),
      None,
      "{q}"
    );
    for sort in [Sort::Newest, Sort::Relevance] {
      let response = client
        .search(
          Some(index),
          &search_body(&translation, sort, 100, None, None),
        )
        .await
        .unwrap();
      let got: BTreeSet<&str> = response.hits.iter().map(|hit| name[&hit.id]).collect();
      assert_eq!(got, expected.iter().copied().collect(), "{q}");
    }
  }
  // The percolator answers proximity leaves as the search does.
  let live = client.reset_live().await.unwrap();
  let leaves: Vec<(argus_os::LeafId, String, Option<u8>, Vec<&str>)> = vec![
    ("東京 タワー", Some(1), vec!["root", "reply"]),
    ("東京 タワー", Some(3), vec!["root", "reply", "mention"]),
    ("東京 タワー", None, vec![]),
    ("nostr relay", Some(2), vec!["comment", "channel"]),
  ]
  .into_iter()
  .map(|(text, slop, expect)| {
    (
      argus_os::leaf_id_near(text, slop),
      text.to_string(),
      slop,
      expect,
    )
  })
  .collect();
  let stored: Vec<_> = leaves
    .iter()
    .map(|(id, text, slop, _)| (id.clone(), stored_leaf(text, *slop)))
    .collect();
  client.put_leaves(&stored).await.unwrap();
  let documents: Vec<_> = events.iter().map(argus_os::percolate_document).collect();
  let result = client
    .percolate(&documents, stored.len(), &live.sentinel)
    .await
    .unwrap();
  for (id, text, slop, expect) in &leaves {
    let got: BTreeSet<&str> = result
      .matches
      .get(id)
      .into_iter()
      .flatten()
      .map(|&slot| name[&events[slot].id])
      .collect();
    assert_eq!(got, expect.iter().copied().collect(), "{text:?}~{slop:?}");
  }
  client.delete_index(index).await.unwrap();
}

/// The counts API body: hour and JST-day histograms over `created_at` (a `long`) with empty
/// buckets, kinds with the rest summed, the query's own filters (expiry, the hidden kind) applied.
#[tokio::test]
#[ignore = "needs ARGUS_OS_URL"]
async fn aggregations_count_hours_days_and_kinds() {
  use argus_os::aggregate::{Bucket, aggregate_body};
  let client = client();
  let index = "argus-test-aggregate";
  client.delete_index(index).await.unwrap();
  client.ensure_events_index(index).await.unwrap();
  // 2026-01-01T00:00:00+09:00
  let midnight: u64 = 1_767_193_200;
  let now = midnight + 3 * 86_400;
  let docs = [
    ("a1", 1, midnight + 10, vec![]),
    ("a2", 1, midnight + 3_600 + 5, vec![]),
    ("a3", 42, midnight + 3_600 + 6, vec![]),
    ("a4", 1, midnight + 86_400 + 1, vec![]),
    ("a5", 30023, midnight + 2 * 86_400, vec![]),
    // expired at `now`: not counted
    (
      "a6",
      1,
      midnight + 20,
      vec![vec!["expiration".to_string(), now.to_string()]],
    ),
    // a follow list: never counted
    ("a7", 3, midnight + 30, vec![]),
  ];
  let ops: Vec<_> = docs
    .iter()
    .enumerate()
    .map(|(i, (key, kind, created_at, tags))| {
      let event = event(&Doc {
        key: (*key).into(),
        content: if *kind == 3 {
          String::new()
        } else {
          "猫".into()
        },
        kind: *kind,
        created_at: *created_at,
        tags: tags.clone(),
        seckey: None,
      });
      BulkOp::Index {
        id: event.id,
        version: i as u64 + 1,
        document: document(&indexed(&event), i as u64 + 1, i as u64 + 1).unwrap(),
      }
    })
    .collect();
  let items = client.bulk(index, &ops).await.unwrap();
  assert!(
    items.iter().all(|item| item.outcome == BulkOutcome::Done),
    "{items:?}"
  );
  client.refresh(index).await.unwrap();
  let keys = BTreeMap::new();
  let context = Context {
    now,
    keys: &keys,
    following: &argus_os::NO_FOLLOWING,
    bots: &argus_os::NO_BOTS,
    similar: None,
  };
  let translation = translate(
    &argus_query::parse("since:2025-12-01").unwrap(),
    &Filter::default(),
    &context,
    None,
  )
  .unwrap();
  let start = i64::try_from(midnight).unwrap();
  let days = client
    .aggregate(
      index,
      &aggregate_body(
        &translation,
        start - 86_400,
        start + 3 * 86_400 - 1,
        Bucket::Day,
        2_000,
      ),
    )
    .await
    .unwrap();
  assert_eq!(
    days.times,
    vec![
      (start - 86_400, 0),
      (start, 3),
      (start + 86_400, 1),
      (start + 2 * 86_400, 1)
    ]
  );
  assert_eq!(days.kinds, vec![(1, 3), (42, 1), (30023, 1)]);
  assert_eq!(days.other_kinds, 0);
  let hours = client
    .aggregate(
      index,
      &aggregate_body(
        &translation,
        start,
        start + 2 * 3_600 - 1,
        Bucket::Hour,
        2_000,
      ),
    )
    .await
    .unwrap();
  assert_eq!(hours.times, vec![(start, 1), (start + 3_600, 2)]);
  client.delete_index(index).await.unwrap();
}

// --- the knn regression guard (design §10) ------------------------------------------------------

/// Deterministic numbers for the guard's synthetic vectors (splitmix64, Box–Muller).
struct Numbers(u64);

impl Numbers {
  fn next(&mut self) -> u64 {
    self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = self.0;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
  }

  fn uniform(&mut self) -> f64 {
    (self.next() >> 11) as f64 / (1u64 << 53) as f64
  }

  fn normal(&mut self) -> f32 {
    let (u, v) = (self.uniform().max(f64::MIN_POSITIVE), self.uniform());
    ((-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * v).cos()) as f32
  }

  fn below(&mut self, n: usize) -> usize {
    (self.next() % n as u64) as usize
  }
}

fn unit(mut v: Vec<f32>) -> Vec<f32> {
  let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
  v.iter_mut().for_each(|x| *x /= norm);
  v
}

/// Around one of `centres` (50 centres, noise 0.6).
fn clustered(numbers: &mut Numbers, centres: &[Vec<f32>]) -> Vec<f32> {
  let centre = &centres[numbers.below(centres.len())];
  unit(centre.iter().map(|c| c + 0.6 * numbers.normal()).collect())
}

struct Guard {
  docs: usize,
  vectors: Vec<Option<Vec<f32>>>,
  alive: Vec<bool>,
  queries: Vec<Vec<f32>>,
}

impl Guard {
  fn new() -> Self {
    let mut numbers = Numbers(7);
    let dims = mapping::EMB_DIMENSIONS;
    let centres: Vec<Vec<f32>> = (0..50)
      .map(|_| (0..dims).map(|_| numbers.normal()).collect())
      .collect();
    let docs = 5000;
    // Sparse, as a real index is: 60% of the documents hold a vector.
    let vectors = (0..docs)
      .map(|_| {
        let vector = clustered(&mut numbers, &centres);
        (numbers.uniform() < 0.6).then_some(vector)
      })
      .collect();
    let queries = (0..50).map(|_| clustered(&mut numbers, &centres)).collect();
    Self {
      docs,
      vectors,
      alive: vec![true; docs],
      queries,
    }
  }

  fn op(&self, i: usize, version: u64) -> BulkOp {
    let event = event(&Doc {
      key: format!("knn-guard-{i}"),
      content: format!("guard {i}"),
      kind: 1,
      // Not in insertion order, so the index sort reorders the documents.
      created_at: 1_700_000_000 + (i as u64 * 7919) % self.docs as u64,
      tags: Vec::new(),
      seckey: None,
    });
    BulkOp::Index {
      id: event.id,
      version,
      document: argus_os::scored_document(
        &indexed(&event),
        version,
        version,
        None,
        Some(argus_os::Embedding {
          version: "guard",
          vector: self.vectors[i].as_deref(),
        }),
        [0; 4],
      )
      .unwrap(),
    }
  }

  async fn load(&self, client: &Client, index: &str, ids: &[usize], version: u64) {
    for batch in ids.chunks(500) {
      let ops: Vec<_> = batch.iter().map(|&i| self.op(i, version)).collect();
      let items = client.bulk(index, &ops).await.unwrap();
      assert!(
        items.iter().all(|item| item.outcome == BulkOutcome::Done),
        "{:?}",
        items.iter().find(|item| item.outcome != BulkOutcome::Done)
      );
      // One segment per batch.
      client.refresh(index).await.unwrap();
    }
  }

  /// Mean recall@k of unfiltered `knn` searches as serve sends them (k 100, rescore oversample 3)
  /// against the exact inner product over the live documents with a vector.
  async fn recall(&self, client: &Client, index: &str, k: usize) -> f64 {
    let ids: Vec<EventId> = (0..self.docs)
      .map(|i| event_id(&format!("knn-guard-{i}")))
      .collect();
    let mut total = 0.0;
    for query in &self.queries {
      let mut exact: Vec<(f32, usize)> = (0..self.docs)
        .filter(|&i| self.alive[i])
        .filter_map(|i| {
          let vector = self.vectors[i].as_ref()?;
          Some((vector.iter().zip(query).map(|(a, b)| a * b).sum(), i))
        })
        .collect();
      exact.sort_by(|a, b| b.0.total_cmp(&a.0));
      let exact: BTreeSet<EventId> = exact.iter().take(k).map(|&(_, i)| ids[i]).collect();
      let mut body = argus_os::semantic::knn_body(query, &json!({"bool": {}}), None);
      // Unfiltered: a selective filter hides the index-sort bug (design §6.3).
      body["query"]["knn"][mapping::EMB_FIELD]
        .as_object_mut()
        .unwrap()
        .remove("filter");
      let got: BTreeSet<EventId> = client
        .search(Some(index), &body)
        .await
        .unwrap()
        .hits
        .iter()
        .take(k)
        .map(|hit| hit.id)
        .collect();
      total += got.intersection(&exact).count() as f64 / exact.len().min(k) as f64;
    }
    total / self.queries.len() as f64
  }
}

/// POST `path` to the test OpenSearch with no body (force-merge; blocking, a test helper).
fn os_post(path: &str) {
  use std::io::{Read, Write};
  let url = std::env::var("ARGUS_OS_URL").unwrap();
  let host = url.trim_start_matches("http://").trim_end_matches('/');
  let mut stream = std::net::TcpStream::connect(host).unwrap();
  write!(
    stream,
    "POST {path} HTTP/1.0\r\nHost: {host}\r\nContent-Length: 0\r\n\r\n"
  )
  .unwrap();
  let mut reply = String::new();
  stream.read_to_string(&mut reply).unwrap();
  assert!(
    reply.starts_with("HTTP/1.1 200") || reply.starts_with("HTTP/1.0 200"),
    "{reply}"
  );
}

/// Recall@10 and @100 of `index` built with the guard's documents: unmerged (one segment per 500),
/// after churn (20% re-indexed, 5% deleted), and force-merged to one segment.
async fn guard_recalls(client: &Client, index: &str, body: Value) -> Vec<(&'static str, f64, f64)> {
  let mut guard = Guard::new();
  client.delete_index(index).await.unwrap();
  client.create_index(index, body).await.unwrap();
  let all: Vec<usize> = (0..guard.docs).collect();
  guard.load(client, index, &all, 1).await;
  let mut out = Vec::new();
  out.push((
    "unmerged",
    guard.recall(client, index, 10).await,
    guard.recall(client, index, 100).await,
  ));
  let mut numbers = Numbers(11);
  let again: Vec<usize> = (0..guard.docs / 5)
    .map(|_| numbers.below(guard.docs))
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();
  guard.load(client, index, &again, 2).await;
  let gone: Vec<usize> = (0..guard.docs / 20)
    .map(|_| numbers.below(guard.docs))
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();
  let deletes: Vec<_> = gone
    .iter()
    .map(|&i| BulkOp::Delete {
      id: event_id(&format!("knn-guard-{i}")),
      version: 3,
    })
    .collect();
  client.bulk(index, &deletes).await.unwrap();
  client.refresh(index).await.unwrap();
  for &i in &gone {
    guard.alive[i] = false;
  }
  out.push((
    "churned",
    guard.recall(client, index, 10).await,
    guard.recall(client, index, 100).await,
  ));
  os_post(&format!("/{index}/_forcemerge?max_num_segments=1"));
  client.refresh(index).await.unwrap();
  out.push((
    "merged",
    guard.recall(client, index, 10).await,
    guard.recall(client, index, 100).await,
  ));
  client.delete_index(index).await.unwrap();
  out
}

/// The index-sort bug guard (design §6.3, §10): the events index as the mirror creates it (sorted,
/// emb Lucene 8x), searched as serve does (k 100, rescore oversample 3) without a filter, on a
/// sparse field, unmerged, churned and merged: recall@10 ≥ 0.95 and recall@100 ≥ 0.9 against
/// exact (calibrated on a clustered synthetic set: 1.00 / 0.94; the bug gives ≈ 0).
/// faiss SQ fp16 in the same sorted index is the negative control: reported, never failed; when it
/// stops being ≈ 0 the index-sort bug is fixed upstream (design §6.3).
#[tokio::test]
#[ignore = "needs ARGUS_OS_URL"]
async fn knn_recall_guard_on_a_sorted_churned_sparse_index() {
  let client = client();
  let body = mapping::events_index_body();
  let recalls = guard_recalls(&client, "argus-test-knn-guard", body.clone()).await;
  eprintln!("knn guard, Lucene 8x with oversample 3: {recalls:?}");
  for (state, at10, at100) in &recalls {
    assert!(
      *at10 >= 0.95 && *at100 >= 0.9,
      "{state}: recall@10 {at10:.3}, @100 {at100:.3}"
    );
  }
  let mut control = body;
  control["mappings"]["properties"][mapping::EMB_FIELD] = json!({
    "type": "knn_vector",
    "dimension": mapping::EMB_DIMENSIONS,
    "space_type": "innerproduct",
    "method": {"name": "hnsw", "engine": "faiss", "parameters": {
      "m": 16, "ef_construction": 128,
      "encoder": {"name": "sq", "parameters": {"bits": 16}},
    }},
  });
  let recalls = guard_recalls(&client, "argus-test-knn-control", control).await;
  // The bug shows in the unmerged segments (a force-merge to one segment hides it).
  let fixed = recalls[0].1 > 0.5;
  eprintln!(
    "knn guard control, faiss SQ fp16 (report only): {recalls:?}{}",
    if fixed {
      " — index-sort bug fixed upstream, design §6.3"
    } else {
      ""
    }
  );
}

/// The stored query of a word (no slop) or proximity quote leaf.
fn stored_leaf(text: &str, slop: Option<u8>) -> serde_json::Value {
  argus_os::TextLeaf {
    text: text.into(),
    quote: slop.is_some(),
    kind: slop.map_or(argus_os::LeafKind::Phrase, argus_os::LeafKind::Near),
    span: argus_query::Span { start: 0, end: 0 },
  }
  .stored_query()
}

/// Whether `leaf` is the whole query `q` (a single-leaf case): its text, a quote's text, or a
/// prefix's stem with its star.
fn canonical_leaf(leaf: &argus_os::TextLeaf, q: &str) -> bool {
  match leaf.kind {
    argus_os::LeafKind::Prefix => q.to_ascii_lowercase() == format!("{}*", leaf.text),
    _ => leaf.text == q.trim_matches('"'),
  }
}
