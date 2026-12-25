//! A named feed (kind 31890) through the whole path: published at the entrance of serve, kept by a
//! real relay, read by ingest and searched with `feed:`; then replaced and deleted the same way.

use super::*;

fn feed(signer: &Signer, time: u64, search: &str) -> Event {
  let definition = json!(["search", search]).to_string();
  let tags = [["d", "cats"], ["title", "Cats"], ["feed", &definition]]
    .map(|tag| tag.map(String::from).to_vec())
    .to_vec();
  signer.event(31890, time, 0, tags)
}

#[test]
fn a_feed_published_at_the_entrance_is_searched_replaced_and_deleted() {
  let env = Fixture::new(1, 10_000, 10_000).with_opensearch();
  let mut ingest = env.launch(
    &[(A, &env.a, 1000, 100, &[1, 31890])],
    Some(json!({})),
    &[],
    None,
  );
  ready(&mut ingest, A);
  let serve = Serve::start(
    env.root(),
    env.opensearch_url(),
    "serve",
    &format!(
      "feeds=true\npublic_origin=\"https://search.example.com\"\nrequests_per_minute=6000\nrequest_burst=1000\nupstream_url=\"ws://{}\"",
      env.a.relay.addr
    ),
  );
  serve.ready();
  let (author, writer) = (Signer::new(11), Signer::new(12));
  let write = |n: usize, text: &str| {
    let mut event = writer.event(1, env.now, n, vec![]);
    event.content = Sensitive::new(text.into());
    writer.sign(&mut event);
    event
  };
  let (cat, dog) = (write(1, "a cat sleeps"), write(2, "a dog runs"));
  let mut socket = relay::dial(serve.ws_addr).unwrap();
  let q = format!(
    "feed:a:31890:{}:cats",
    author.event(1, 1, 0, vec![]).pubkey.to_hex()
  );
  assert_eq!(serve.search(&q, 10, None).1["code"], "feed_not_found");

  for event in [&cat, &dog, &feed(&author, env.now, "cat")] {
    Relay::publish(&mut socket, event);
  }
  let found = |expected: &Event| {
    wait("the feed answers", || {
      let (_, body) = serve.search(&q, 10, None);
      let hits = body["hits"].as_array()?;
      (hits.len() == 1 && hits[0]["event"]["id"] == json!(expected.id)).then_some(())
    });
  };
  found(&cat);
  // Combined with more, and never a result of its own unless it is asked for.
  assert_eq!(
    serve.search(&format!("{q} -sleeps"), 10, None).1["hits"],
    json!([])
  );
  let all = serve.search("since:2000-01-01", 10, None).1;
  assert_eq!(all["hits"].as_array().unwrap().len(), 2);
  let feeds = serve.search("kind:31890", 10, None).1;
  assert_eq!(feeds["hits"].as_array().unwrap().len(), 1);

  let next = feed(&author, env.now + 1, "dog");
  Relay::publish(&mut socket, &next);
  found(&dog);

  let address = format!("31890:{}:cats", next.pubkey.to_hex());
  let gone = author.event(5, env.now + 2, 0, vec![vec!["a".into(), address]]);
  Relay::publish(&mut socket, &gone);
  wait("the feed is gone", || {
    (serve.search(&q, 10, None).1["code"] == "feed_not_found").then_some(())
  });
  let (status, _) = ingest.stop();
  assert_eq!(status.code(), Some(0));
}
