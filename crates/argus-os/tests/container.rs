//! Tests against a real OpenSearch 3.5.0 with analysis-sudachi and analysis-icu (the image of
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
  let client = client();
  let vectors = vectors();
  let ours = client.reset_live().await.unwrap();
  // Every distinct word/quote leaf of the single-leaf vectors.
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
      };
      let translation = translate(&query, &Filter::default(), &context, None).ok()?;
      match translation.leaves.as_slice() {
        [leaf] if leaf.text == case.q.trim_matches('"') => {
          Some((leaf.id(), (leaf.text.clone(), case.expect.clone())))
        }
        _ => None,
      }
    })
    .collect();
  assert!(leaves.len() >= 20, "{}", leaves.len());
  let registered: Vec<_> = leaves
    .iter()
    .map(|(id, (text, _))| (id.clone(), text.clone()))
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
  for (id, (text, expect)) in &leaves {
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
    .put_leaves(&[(leaf_id("猫"), "猫".into())])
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
  let lost = client.put_leaves(&[(leaf_id("猫"), "猫".into())]).await;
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
