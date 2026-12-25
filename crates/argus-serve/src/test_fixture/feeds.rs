//! Named feeds (`feed:`, `me:`) through HTTP search, counts, COUNT, REQ and live.

use argus_nostr::Event;
use serde_json::{Value, json};

use super::*;

const AUTHOR: [u8; 32] = [21; 32];

fn config() -> ServeConfig {
  ServeConfig {
    feeds: true,
    public_origin: Some("https://search.example.com".into()),
    ..ServeConfig::default()
  }
}

/// The feed `d` with `definition`, `age` seconds old.
fn feed(d: &str, definition: &Value, age: u64) -> Event {
  let definition = definition.to_string();
  let tags: &[&[&str]] = &[
    &["d", d],
    &["title", "omega feed"],
    &["feed", definition.as_str()],
  ];
  signed("omega", 31890, unix_now() - age, tags, AUTHOR)
}

fn author() -> String {
  signed("", 1, 1, &[], AUTHOR).pubkey.to_hex()
}

fn term(d: &str) -> String {
  format!("feed:a:31890:{}:{d}", author())
}

fn post(text: &str, age: u64, key: u8) -> Event {
  signed(text, 1, unix_now() - age, &[], [key; 32])
}

fn ids(page: &Value) -> Vec<Value> {
  page["hits"]
    .as_array()
    .unwrap_or_else(|| panic!("{page}"))
    .iter()
    .map(|hit| hit["event"]["id"].clone())
    .collect()
}

async fn gate(events: Vec<Event>) -> GateFixture {
  let gate = GateFixture::new(config()).await;
  let events: Vec<_> = (2..).zip(events).map(|(seq, event)| (event, seq)).collect();
  gate.publish(2, events);
  wait_for_batch(&gate.app, 2).await;
  gate
}

/// The next batch: `events`, which are there, and `new`.
fn add(gate: &GateFixture, events: Vec<Event>, new: [Event; 2]) {
  gate.publish(
    3,
    (2..)
      .zip(events.into_iter().chain(new))
      .map(|(seq, event)| (event, seq)),
  );
}

async fn code(gate: &GateFixture, q: &str) -> (u16, Value) {
  let (status, page) = forwarded_page(gate.addr, json!({"q": q})).await;
  (status, page["code"].clone())
}

/// Every path searches with what the feed says: search, counts, COUNT, a REQ and what arrives later.
#[tokio::test]
async fn a_feed_answers_the_same_on_every_path() {
  let (a, b, c) = (
    post("omega one", 30, 1),
    post("omega two", 20, 2),
    post("kappa", 10, 1),
  );
  let definition = json!([
    "intersection",
    ["search", "omega -two"],
    ["relay", "wss://search.example.com/"]
  ]);
  let events = vec![a.clone(), b.clone(), c.clone(), feed("x", &definition, 40)];
  let gate = gate(events.clone()).await;
  let x = term("x");
  let search = |q: String| forwarded_page(gate.addr, json!({"q": q}));
  for (q, expected) in [
    // the feed itself says omega as well, and is not found
    (x.clone(), vec![&a]),
    (format!("{x} OR kappa"), vec![&c, &a]),
    (format!("omega -{x}"), vec![&b]),
    (format!("{x} -from:{}", a.pubkey.to_hex()), vec![]),
  ] {
    let (status, page) = search(q.clone()).await;
    assert_eq!(status, 200, "{q}: {page}");
    let expected: Vec<_> = expected.iter().map(|event| json!(event.id)).collect();
    assert_eq!(ids(&page), expected, "{q}");
    assert!(page.get("warnings").is_none(), "{page}");
  }
  let (status, counts) = http_post(
    gate.addr,
    "/api/aggregate",
    json!({"q": x}),
    &[
      ("X-Forwarded-For", "192.0.2.50"),
      ("Content-Type", "application/json"),
    ],
  )
  .await;
  assert_eq!(
    (status, &counts["kinds"]),
    (200, &json!([[1, 1]])),
    "{counts}"
  );
  let mut ws = gate.ws("192.0.2.51").await.unwrap();
  assert_eq!(
    gate_wire(&mut ws, json!(["COUNT", "c", {"search": x}])).await,
    json!(["COUNT", "c", {"approximate": true, "count": 1}])
  );
  assert_eq!(
    gate_wire(&mut ws, json!(["REQ", "r", {"search": x}])).await,
    json!(["EVENT", "r", a])
  );
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "r"]));
  gate.registered(1).await;
  let (no, yes) = (post("omega two", 1, 3), post("omega three", 0, 3));
  add(&gate, events, [no, yes.clone()]);
  assert_eq!(gate_recv(&mut ws).await, json!(["EVENT", "r", yes]));
}

/// Feeds are found by those who ask for them, and what a feed says cannot ask.
#[tokio::test]
async fn feed_events_are_found_only_when_asked_for() {
  let kinds = feed("kinds", &json!(["kind", 1, 31890]), 30);
  let note = post("omega", 20, 1);
  let gate = gate(vec![kinds.clone(), note.clone()]).await;
  let search = |body: Value| forwarded_page(gate.addr, body);
  let (_, page) = search(json!({"q": "omega"})).await;
  assert_eq!(ids(&page), [json!(note.id)]);
  let (_, page) = search(json!({"q": format!("omega {}", term("kinds"))})).await;
  assert_eq!(ids(&page), [json!(note.id)]);
  let (_, page) = search(json!({"q": "omega kind:31890"})).await;
  assert_eq!(ids(&page), [json!(kinds.id)]);
  let mut ws = gate.ws("192.0.2.52").await.unwrap();
  for filter in [
    json!({"search": "omega", "kinds": [31890]}),
    json!({"search": "since:2000-01-01", "ids": [kinds.id]}),
  ] {
    assert_eq!(
      gate_wire(&mut ws, json!(["COUNT", "c", filter])).await[2],
      json!({"approximate": true, "count": 1})
    );
  }
}

#[tokio::test]
async fn a_feed_that_cannot_be_used_says_why() {
  let me = author();
  let words = |n: usize| {
    let mut list = vec![json!("search")];
    list.extend((0..n).map(|i| json!(format!("w{i}"))));
    Value::from(list)
  };
  let follows = |n: usize| {
    let mut list = vec![json!("scope")];
    list.extend(std::iter::repeat_n(json!("follows"), n));
    Value::from(list)
  };
  let mut gone = feed("gone", &json!(["kind", 1]), 10);
  gone.tags.push(vec!["expiration".into(), "1".into()]);
  let mut plain = feed("plain", &json!([]), 10);
  plain.tags.retain(|tag| tag[0] != "feed");
  // an event whose second `d` names another feed is not that feed
  let mut second = feed("second", &json!(["search", "kappa"]), 1);
  second.tags.push(vec!["d".into(), "real".into()]);
  let mut events = vec![
    gone,
    plain,
    second,
    feed("real", &json!(["search", "starting"]), 30),
    feed("loop", &json!(["search", term("loop")]), 10),
    feed("1", &json!(["search", term("2")]), 10),
    feed("2", &json!(["search", term("3")]), 10),
    feed("3", &json!(["search", term("4")]), 10),
    feed("4", &json!(["search", "starting"]), 10),
    feed("dangling", &json!(["search", term("none")]), 10),
    feed("broken", &json!(["search", "("]), 10),
    feed("wot", &json!(["wot", {"min": 1}]), 10),
    feed(
      "elsewhere",
      &json!(["intersection", ["kind", 1], ["relay", "wss://x.example"]]),
      10,
    ),
    feed("many", &words(65), 10),
    feed("full", &words(64), 10),
    feed("mine", &json!(["scope", "self"]), 10),
    feed("follows", &follows(8), 10),
    feed("lists", &follows(9), 10),
    feed("likes", &json!(["search", "starting likes:>=1"]), 10),
  ];
  let mut nine = vec![json!("search")];
  for i in 0..9 {
    events.push(feed(&format!("n{i}"), &json!(["search", "starting"]), 10));
    nine.push(json!(term(&format!("n{i}"))));
  }
  events.push(feed("nine", &nine.into(), 10));
  let gate = gate(events).await;
  for (q, expected) in [
    (term("real"), None),
    (term("2"), None),
    (term("none"), Some((422, "feed_not_found"))),
    (
      format!("starting -{}", term("none")),
      Some((422, "feed_not_found")),
    ),
    (term("gone"), Some((422, "feed_not_found"))),
    (term("dangling"), Some((422, "feed_not_found"))),
    (term("loop"), Some((422, "feed_cycle"))),
    (term("1"), Some((422, "feed_too_deep"))),
    (term("broken"), Some((422, "invalid_feed"))),
    (term("wot"), Some((422, "unsupported_feed"))),
    (term("plain"), Some((422, "unsupported_feed"))),
    (term("elsewhere"), Some((422, "unsupported_feed"))),
    (term("many"), Some((422, "feed_too_large"))),
    (term("full"), None),
    (
      format!("{} starting", term("full")),
      Some((422, "feed_too_large")),
    ),
    (term("nine"), Some((422, "feed_too_large"))),
    (term("mine"), Some((400, "me_required"))),
    ("from:me".into(), Some((400, "me_required"))),
    (format!("{} me:{me}", term("mine")), None),
    (format!("{} me:{me}", term("follows")), None),
    (
      format!("{} me:{me}", term("lists")),
      Some((422, "feed_too_large")),
    ),
    (
      format!("{} -following:{me} me:{me}", term("follows")),
      Some((422, "feed_too_large")),
    ),
    (term("likes"), Some((422, "unsupported_operator"))),
    ("feed:x".into(), Some((400, "invalid_value"))),
  ] {
    let expected = expected.map_or((200, Value::Null), |(status, code)| (status, json!(code)));
    assert_eq!(code(&gate, &q).await, expected, "{q}");
  }
  // the error names the term
  let q = format!("starting {}", term("none"));
  let (_, page) = forwarded_page(gate.addr, json!({"q": q})).await;
  assert_eq!(page["span"], json!({"start": 9, "end": q.len()}), "{page}");
  let mut ws = gate.ws("192.0.2.53").await.unwrap();
  for command in ["REQ", "COUNT"] {
    assert_eq!(
      gate_wire(&mut ws, json!([command, "r", {"search": term("none")}])).await,
      json!(["CLOSED", "r", "invalid: feed not found"])
    );
  }
  // over all filters of a request
  let lists = json!({"search": format!("{} me:{me}", term("follows"))});
  for command in ["REQ", "COUNT"] {
    let reply = gate_wire(&mut ws, json!([command, "r", lists, lists])).await;
    assert_eq!(reply[0], "CLOSED", "{reply}");
    assert!(
      reply[2].as_str().unwrap().contains("following: (8)"),
      "{reply}"
    );
  }
  let metrics = String::from_utf8(gate.app.metrics.encode()).unwrap();
  for result in ["ok", "feed_not_found", "feed_cycle", "feed_too_deep"] {
    let name = format!("argus_serve_feeds_total{{result=\"{result}\"}}");
    assert!(metric(&metrics, &name).unwrap() > 0.0, "{result}");
  }
  assert!(!metrics.contains(&me));
  // the parser alone reads no feed
  let headers = [
    ("X-Forwarded-For", "192.0.2.54"),
    ("Content-Type", "application/json"),
  ];
  let body = json!({"q": term("none")});
  let (status, parsed) = http_post(gate.addr, "/api/query/parse", body, &headers).await;
  assert_eq!((status, &parsed["canonical"]), (200, &json!(term("none"))));
}

/// Off by default: `feed:` is refused; `me:` is grammar and works.
#[tokio::test]
async fn feeds_are_off_until_they_are_switched_on() {
  let gate = GateFixture::new(ServeConfig::default()).await;
  let refused = (422, json!("unsupported_operator"));
  assert_eq!(code(&gate, &term("x")).await, refused);
  assert_eq!(
    code(&gate, &format!("starting -{}", term("x"))).await,
    refused
  );
  let mine = format!("starting -from:me me:{}", author());
  assert_eq!(code(&gate, &mine).await, (200, Value::Null));
}

/// The pages of one cursor are of one feed: a feed that was replaced ends them.
#[tokio::test]
async fn a_replaced_feed_applies_at_once_and_ends_the_pages_before() {
  let posts: Vec<_> = (0..3).map(|i| post("omega", 10 + i, 1)).collect();
  let kappa = post("kappa", 5, 1);
  let first = feed("x", &json!(["search", "omega"]), 50);
  let mut events = posts.clone();
  events.extend([kappa.clone(), first.clone()]);
  let gate = gate(events).await;
  let search = |cursor: Option<Value>| {
    let mut body = json!({"q": term("x"), "limit": 1});
    if let Some(cursor) = cursor {
      body["cursor"] = cursor;
    }
    forwarded_page(gate.addr, body)
  };
  let (_, page) = search(None).await;
  let (status, page) = search(Some(page["next_cursor"].clone())).await;
  assert_eq!((status, ids(&page)), (200, vec![json!(posts[1].id)]));
  let index = fake(&gate.app);
  index.index([(feed("x", &json!(["search", "kappa"]), 1), 9)]);
  index.remove(&[first.id]);
  let (status, gone) = search(Some(page["next_cursor"].clone())).await;
  assert_eq!((status, &gone["code"]), (409, &json!("cursor_expired")));
  let (_, page) = search(None).await;
  assert_eq!(ids(&page), [json!(kappa.id)]);
}

/// The order of a feed is used when it is the whole search; what the request says wins.
#[tokio::test]
async fn a_feed_may_say_how_to_sort() {
  let gate = gate(vec![
    post("omega", 10, 1),
    feed("r", &json!(["search", "omega sort:relevance"]), 10),
  ])
  .await;
  let search = |body: Value| forwarded_page(gate.addr, body);
  let score = |page: &Value| page["hits"][0]["score"].clone();
  let (_, page) = search(json!({"q": term("r")})).await;
  assert!(score(&page).is_number(), "{page}");
  let (status, page) = search(json!({"q": term("r"), "sort": "newest"})).await;
  assert_eq!((status, score(&page)), (200, Value::Null), "{page}");
  assert!(page.get("warnings").is_none());
  let (_, page) = search(json!({"q": format!("{} OR kappa", term("r"))})).await;
  assert_eq!(score(&page), Value::Null);
  assert_eq!(page["warnings"], json!(["ignored_feed_modifiers"]));
  // a ranking is answered once
  let mut ws = gate.ws("192.0.2.55").await.unwrap();
  let reply = gate_wire(&mut ws, json!(["REQ", "r", {"search": term("r")}])).await;
  assert_eq!(reply[0], "EVENT");
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "r"]));
  assert_eq!(gate_recv(&mut ws).await[0], "CLOSED");
}

/// Two readers of one feed each get their own posts, also from the shared matching of live posts.
#[tokio::test]
async fn me_is_another_person_for_each_subscription() {
  let events = vec![feed("mine", &json!(["scope", "self"]), 10)];
  let gate = gate(events.clone()).await;
  let mut readers = Vec::new();
  for key in [1, 2] {
    let me = post("", 0, key).pubkey.to_hex();
    let mut ws = gate.ws(&format!("192.0.2.6{key}")).await.unwrap();
    let request = json!(["REQ", "m", {"search": format!("{} me:{me}", term("mine"))}]);
    assert_eq!(gate_wire(&mut ws, request).await, json!(["EOSE", "m"]));
    readers.push(ws);
  }
  gate.registered(2).await;
  let (one, two) = (post("first", 1, 1), post("second", 0, 2));
  add(&gate, events, [one.clone(), two.clone()]);
  assert_eq!(gate_recv(&mut readers[0]).await, json!(["EVENT", "m", one]));
  assert_eq!(gate_recv(&mut readers[1]).await, json!(["EVENT", "m", two]));
}

/// Asking for feeds by kind and a feed whose definition is that kind are not one search, also in
/// the shared matching of live posts.
#[tokio::test]
async fn a_feed_of_feeds_gets_no_new_feeds() {
  let events = vec![feed("kinds", &json!(["kind", 31890]), 10)];
  let gate = gate(events.clone()).await;
  let mut readers = Vec::new();
  for (n, q) in [term("kinds"), "kind:31890".into()].iter().enumerate() {
    let mut ws = gate.ws(&format!("192.0.2.7{n}")).await.unwrap();
    let mut reply = gate_wire(&mut ws, json!(["REQ", "k", {"search": q}])).await;
    if n == 1 {
      assert_eq!(reply, json!(["EVENT", "k", events[0]]));
      reply = gate_recv(&mut ws).await;
    }
    assert_eq!(reply, json!(["EOSE", "k"]));
    readers.push(ws);
  }
  gate.registered(2).await;
  let new = [
    feed("new", &json!(["kind", 1]), 1),
    feed("newer", &json!(["kind", 1]), 0),
  ];
  add(&gate, events, new.clone());
  for event in new {
    assert_eq!(
      gate_recv(&mut readers[1]).await,
      json!(["EVENT", "k", event])
    );
  }
  let quiet = tokio::time::timeout(Duration::from_millis(500), gate_recv(&mut readers[0])).await;
  assert!(quiet.is_err(), "{quiet:?}");
}
