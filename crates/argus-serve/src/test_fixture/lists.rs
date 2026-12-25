//! Lists of people (`in:`) through HTTP search, further pages, counts, COUNT, REQ and live, typed and
//! in a feed.

use argus_nostr::Event;
use serde_json::{Value, json};

use super::*;

const OWNER: [u8; 32] = [21; 32];

fn config() -> ServeConfig {
  ServeConfig {
    lists: true,
    feeds: true,
    public_origin: Some("https://search.example.com".into()),
    ..ServeConfig::default()
  }
}

fn key(secret: u8) -> String {
  signed("", 1, 1, &[], [secret; 32]).pubkey.to_hex()
}

/// The list `d` of `members`, `age` seconds old. Its name and text say omega.
fn list(kind: u16, d: &str, members: &[String], age: u64) -> Event {
  let mut tags = vec![vec!["d", d], vec!["title", "omega"], vec!["t", "omega"]];
  tags.extend(members.iter().map(|member| vec!["p", member]));
  let tags: Vec<_> = tags.iter().map(Vec::as_slice).collect();
  signed("omega", kind, unix_now() - age, &tags, OWNER)
}

fn term(kind: u16, d: &str) -> String {
  format!("in:a:{kind}:{}:{d}", key(21))
}

fn feed(d: &str, definition: &Value) -> (Event, String) {
  let definition = definition.to_string();
  let event = signed(
    "",
    31890,
    unix_now() - 10,
    &[&["d", d], &["feed", &definition]],
    OWNER,
  );
  (event, format!("feed:a:31890:{}:{d}", key(21)))
}

/// `["list", …]` of the lists `names` of kind 30000.
fn part(names: &[&str]) -> Value {
  let addresses: Vec<_> = names
    .iter()
    .map(|d| format!("30000:{}:{d}", key(21)))
    .collect();
  json!(["list", {"addresses": addresses}])
}

fn post(text: &str, age: u64, secret: u8) -> Event {
  signed(text, 1, unix_now() - age, &[], [secret; 32])
}

fn ids(page: &Value) -> Vec<Value> {
  page["hits"]
    .as_array()
    .unwrap_or_else(|| panic!("{page}"))
    .iter()
    .map(|hit| hit["event"]["id"].clone())
    .collect()
}

async fn gate(config: ServeConfig, events: &[Event]) -> GateFixture {
  let gate = GateFixture::new(config).await;
  gate.publish(
    2,
    (2..).zip(events).map(|(seq, event)| (event.clone(), seq)),
  );
  wait_for_batch(&gate.app, 2).await;
  gate
}

async fn counts(gate: &GateFixture, q: &str) -> (u16, Value) {
  let headers = [
    ("X-Forwarded-For", "192.0.2.50"),
    ("Content-Type", "application/json"),
  ];
  http_post(gate.addr, "/api/aggregate", json!({"q": q}), &headers).await
}

/// Every path means the same people, and a live subscription keeps them.
#[tokio::test]
async fn a_list_answers_the_same_on_every_path() {
  let (a, b, c) = (
    post("omega one", 30, 1),
    post("omega two", 20, 2),
    post("omega three", 10, 3),
  );
  let (by_list, by_feed) = feed(
    "f",
    &json!(["intersection", part(&["x"]), ["search", "omega"]]),
  );
  let events = vec![
    a.clone(),
    b.clone(),
    c.clone(),
    list(30000, "x", &[key(1), key(2)], 40),
    list(39089, "pack", &[key(3), "npub1x".into()], 40),
    by_list,
  ];
  let gate = gate(config(), &events).await;
  let (x, pack) = (term(30000, "x"), term(39089, "pack"));
  let search = |q: String| forwarded_page(gate.addr, json!({"q": q}));
  for (q, expected) in [
    (x.clone(), vec![&b, &a]),
    (format!("omega -{x}"), vec![&c]),
    (format!("{x} -two"), vec![&a]),
    (format!("{pack} OR one"), vec![&c, &a]),
    (format!("omega -({x} OR {pack})"), vec![]),
    (by_feed.clone(), vec![&b, &a]),
    (format!("omega -{by_feed}"), vec![&c]),
    (format!("{by_feed} {pack}"), vec![]),
  ] {
    let (status, page) = search(q.clone()).await;
    assert_eq!(status, 200, "{q}: {page}");
    let expected: Vec<_> = expected.iter().map(|event| json!(event.id)).collect();
    assert_eq!(ids(&page), expected, "{q}");
    assert!(page.get("warnings").is_none(), "{page}");
  }
  for q in [&x, &by_feed] {
    let (status, counts) = counts(&gate, q).await;
    assert_eq!((status, &counts["kinds"]), (200, &json!([[1, 2]])), "{q}");
  }
  let mut ws = gate.ws("192.0.2.51").await.unwrap();
  for q in [&x, &by_feed] {
    assert_eq!(
      gate_wire(&mut ws, json!(["COUNT", "c", {"search": q}])).await[2],
      json!({"approximate": true, "count": 2})
    );
  }
  assert_eq!(
    gate_wire(&mut ws, json!(["REQ", "r", {"search": x}])).await,
    json!(["EVENT", "r", b])
  );
  assert_eq!(gate_recv(&mut ws).await, json!(["EVENT", "r", a]));
  assert_eq!(gate_recv(&mut ws).await, json!(["EOSE", "r"]));
  gate.registered(1).await;
  // The list changes: the open subscription keeps its people, the next search has the new ones.
  let next = list(30000, "x", &[key(3)], 0);
  let (no, yes) = (post("new three", 1, 3), post("new one", 0, 1));
  let mut now = events.clone();
  now.remove(3);
  now.extend([next, no.clone(), yes.clone()]);
  gate.publish(3, (2..).zip(now).map(|(seq, event)| (event, seq + 10)));
  let mut live = gate_recv(&mut ws).await;
  // the posts of before were published again under new numbers
  while live[2]["content"] != "new one" {
    assert_ne!(live[2]["pubkey"], json!(key(3)), "{live}");
    live = gate_recv(&mut ws).await;
  }
  let (_, page) = search(x).await;
  assert_eq!(ids(&page), [json!(no.id), json!(c.id)]);
}

/// A list that cannot be used is an error wherever it stands, never everybody and never ignored.
#[tokio::test]
async fn a_list_that_cannot_be_used_is_an_error() {
  let member = [key(1)];
  let mut expired = list(30000, "expired", &member, 10);
  expired.tags.push(vec!["expiration".into(), "1".into()]);
  let mut secret = list(30000, "secret", &[], 10);
  secret.content = argus_nostr::Sensitive::new("encrypted".into());
  let mut second = list(30000, "second", &member, 1);
  second.tags.push(vec!["d".into(), "real".into()]);
  let mut events = vec![
    expired,
    secret,
    second,
    list(30000, "real", &[key(2)], 30),
    list(39089, "pack", &member, 10),
  ];
  let mut feeds = Vec::new();
  for (d, definition) in [
    (
      "gone",
      json!(["union", part(&["real", "none"]), ["kind", 1]]),
    ),
    ("minus", json!(["difference", ["kind", 1], part(&["none"])])),
    ("empty", part(&["secret"])),
    ("nothing", json!(["list", {"addresses": []}])),
    ("mute", part(&["mute"])),
    ("ok", part(&["real"])),
  ] {
    let (event, term) = feed(d, &definition);
    events.push(event);
    feeds.push(term);
  }
  let (nested, outer) = feed("outer", &json!(["search", format!("omega -{}", feeds[2])]));
  events.push(nested);
  events.push(post("omega", 5, 2));
  let gate = gate(config(), &events).await;
  let (not_found, empty) = ("list_not_found", "list_empty");
  let mut cases = vec![
    (feeds[0].clone(), not_found),
    (feeds[1].clone(), not_found),
    (feeds[2].clone(), empty),
    (feeds[3].clone(), "invalid_feed"),
    (feeds[4].clone(), "unsupported_feed"),
    (outer, empty),
    (term(30000, "real"), ""),
    (feeds[5].clone(), ""),
  ];
  for (d, code) in [
    ("none", not_found),
    ("expired", not_found),
    // of another kind
    ("pack", not_found),
    ("secret", empty),
  ] {
    let term = term(30000, d);
    for q in [
      term.clone(),
      format!("omega -{term}"),
      format!("omega OR {term}"),
      format!("omega -(kappa {term})"),
      format!("{} {term}", self::term(30000, "real")),
    ] {
      cases.push((q, code));
    }
  }
  let messages = [
    (not_found, "invalid: list not found"),
    (empty, "invalid: the list names nobody in public"),
  ];
  let mut ws = gate.ws("192.0.2.53").await.unwrap();
  for (q, code) in &cases {
    let expected = if code.is_empty() {
      (200, Value::Null)
    } else {
      (422, json!(code))
    };
    let (status, page) = forwarded_page(gate.addr, json!({"q": q})).await;
    assert_eq!((status, page["code"].clone()), expected, "{q}");
    let (status, counts) = counts(&gate, q).await;
    assert_eq!((status, counts["code"].clone()), expected, "{q}");
    if let Some((_, message)) = messages.iter().find(|(known, _)| known == code) {
      for command in ["REQ", "COUNT"] {
        assert_eq!(
          gate_wire(&mut ws, json!([command, "r", {"search": q}])).await,
          json!(["CLOSED", "r", message]),
          "{q}"
        );
      }
    }
  }
  // the error names the term, or the feed that brought it
  for bad in [term(30000, "none"), feeds[0].clone()] {
    let q = format!("omega {bad}");
    let (_, page) = forwarded_page(gate.addr, json!({"q": q})).await;
    assert_eq!(page["span"], json!({"start": 6, "end": q.len()}), "{page}");
  }
  let metrics = String::from_utf8(gate.app.metrics.encode()).unwrap();
  for result in ["hit", "miss", "not_found", "empty"] {
    let name = format!("argus_serve_lists_total{{result=\"{result}\"}}");
    assert!(metric(&metrics, &name).unwrap() > 0.0, "{result}");
  }
  assert!(!metrics.contains(&key(21)));
}

/// Deleted between two pages: the next page says so.
#[tokio::test]
async fn a_list_that_goes_away_ends_the_pages() {
  let members = list(30000, "x", &[key(1)], 40);
  let mut events: Vec<_> = (0..3).map(|i| post("omega", 10 + i, 1)).collect();
  events.push(members.clone());
  let gate = gate(config(), &events).await;
  let q = term(30000, "x");
  let (_, page) = forwarded_page(gate.addr, json!({"q": q, "limit": 1})).await;
  let next = json!({"q": q, "limit": 1, "cursor": page["next_cursor"]});
  let (_, page) = forwarded_page(gate.addr, next.clone()).await;
  assert_eq!(ids(&page), [json!(events[1].id)]);
  fake(&gate.app).remove(&[members.id]);
  let (status, page) = forwarded_page(gate.addr, next).await;
  assert_eq!((status, &page["code"]), (422, &json!("list_not_found")));
}

/// The people of a list are kept by its event, the time it ends is still looked at.
#[tokio::test]
async fn a_list_in_the_cache_still_expires() {
  let (post, mut members) = (post("omega", 10, 1), list(30000, "x", &[key(1)], 40));
  let end = unix_now() + 3;
  members
    .tags
    .push(vec!["expiration".into(), end.to_string()]);
  let gate = gate(config(), &[post.clone(), members]).await;
  let q = json!({"q": term(30000, "x")});
  for _ in 0..2 {
    let (_, page) = forwarded_page(gate.addr, q.clone()).await;
    assert_eq!(ids(&page), [json!(post.id)]);
  }
  let hits = r#"argus_serve_lists_total{result="hit"}"#;
  let metrics = String::from_utf8(gate.app.metrics.encode()).unwrap();
  assert_eq!(metric(&metrics, hits), Some(1.0));
  while unix_now() < end {
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  let (status, page) = forwarded_page(gate.addr, q).await;
  assert_eq!((status, &page["code"]), (422, &json!("list_not_found")));
}

/// Nobody finds a list, its name or whom it names by searching.
#[tokio::test]
async fn lists_are_never_a_result() {
  let named = key(1);
  let hidden = list(30000, "x", std::slice::from_ref(&named), 10);
  let pack = list(39089, "y", std::slice::from_ref(&named), 10);
  let note = post("omega", 20, 4);
  let gate = gate(config(), &[hidden.clone(), pack.clone(), note.clone()]).await;
  for q in [
    "omega",
    "title:omega",
    "t:omega",
    "kind:30000 OR kind:39089",
    "since:2000-01-01",
    &format!("to:{named}"),
    &format!("from:{}", key(21)),
  ] {
    let (status, page) = forwarded_page(gate.addr, json!({"q": q})).await;
    assert_eq!(status, 200, "{q}: {page}");
    assert!(ids(&page).iter().all(|id| *id == json!(note.id)), "{q}");
  }
  let mut ws = gate.ws("192.0.2.52").await.unwrap();
  let any = "since:2000-01-01";
  for filter in [
    json!({"search": any, "kinds": [30000, 39089]}),
    json!({"search": any, "kinds": [30000], "#p": [named]}),
    json!({"search": any, "kinds": [30000], "authors": [key(21)], "#d": ["x"]}),
    json!({"search": any, "ids": [hidden.id, pack.id]}),
  ] {
    assert_eq!(
      gate_wire(&mut ws, json!(["COUNT", "c", filter])).await[2]["count"],
      0,
      "{filter}"
    );
    assert_eq!(
      gate_wire(&mut ws, json!(["REQ", "r", filter])).await,
      json!(["EOSE", "r"])
    );
  }
  let similar = format!("similar:{}", hidden.id.to_hex());
  let (status, _) = forwarded_page(gate.addr, json!({"q": similar})).await;
  assert_eq!(status, 422);
}

#[tokio::test]
async fn the_lists_of_a_request_are_bounded() {
  let people = |from: usize, n: usize| -> Vec<_> {
    (from..from + n)
      .map(|i| format!("{:064x}", i + 1))
      .collect()
  };
  let mut events: Vec<_> = (0..9)
    .map(|i| list(30000, &format!("n{i}"), &people(i, 1), 10))
    .collect();
  events.push(list(30000, "big", &people(0, 6_000), 10));
  events.push(list(30000, "half", &people(6_000, 20_000), 10));
  let follows: Vec<_> = people(30_000, 15_000);
  let follows: Vec<_> = follows.iter().map(|key| ["p", key]).collect();
  let follows: Vec<_> = follows.iter().map(|tag| &tag[..]).collect();
  events.push(signed("", 3, unix_now() - 10, &follows, OWNER));
  let gate = gate(config(), &events).await;
  let n = |range: std::ops::Range<usize>| -> String {
    let terms: Vec<_> = range.map(|i| term(30000, &format!("n{i}"))).collect();
    terms.join(" OR ")
  };
  let big = |uses: usize| vec![term(30000, "big"); uses].join(" ");
  let all = format!(
    "{} following:{}",
    [term(30000, "big"), term(30000, "half")].join(" "),
    key(21)
  );
  let mut ws = gate.ws("192.0.2.54").await.unwrap();
  for (filters, ok) in [
    // eight different ones over all filters
    (vec![n(0..4), n(4..8), n(0..2)], true),
    (vec![n(0..3), n(3..6), n(6..9)], false),
    // each use sends the whole list
    (vec![big(3), big(3)], true),
    (vec![big(3), big(4)], false),
    // together with follow lists
    (vec![all], false),
  ] {
    let mut frame = vec![json!("COUNT"), json!("c")];
    frame.extend(filters.iter().map(|q| json!({"search": q})));
    let reply = gate_wire(&mut ws, frame.into()).await;
    if ok {
      assert_eq!(reply[0], "COUNT", "{reply}");
    } else {
      assert_eq!(
        reply[2],
        "invalid: too many lists (8) or people in them (40000) in one request"
      );
    }
  }
}

/// Off by default, typed or brought by a feed, and before any list is read.
#[tokio::test]
async fn lists_are_off_until_they_are_switched_on() {
  let (by_list, by_feed) = feed("f", &part(&["x"]));
  let events = [list(30000, "x", &[key(1)], 10), by_list];
  let off = ServeConfig {
    lists: false,
    ..config()
  };
  assert!(!ServeConfig::default().lists);
  let gate = gate(off, &events).await;
  let mut ws = gate.ws("192.0.2.55").await.unwrap();
  let x = term(30000, "x");
  for q in [
    x.clone(),
    format!("omega -{x}"),
    term(30000, "none"),
    by_feed,
  ] {
    let (status, page) = forwarded_page(gate.addr, json!({"q": q})).await;
    let refused = (422, &json!("unsupported_operator"));
    assert_eq!((status, &page["code"]), refused, "{q}");
    let (status, page) = counts(&gate, &q).await;
    assert_eq!((status, &page["code"]), refused, "{q}");
    for command in ["REQ", "COUNT"] {
      let reply = gate_wire(&mut ws, json!([command, "r", {"search": q}])).await;
      assert_eq!(reply[0], "CLOSED", "{reply}");
    }
  }
}
