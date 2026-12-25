//! A list of people (kind 30000) through the whole path: published at the entrance of serve, kept by
//! a real relay, read by ingest and used with `in:`; then replaced and deleted the same way.

use super::*;

#[test]
fn a_list_published_at_the_entrance_is_searched_replaced_and_deleted() {
  let env = Fixture::new(1, 10_000, 10_000).with_opensearch();
  let mut ingest = env.launch(
    &[(A, &env.a, 1000, 100, &[1, 30000, 39089])],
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
      "lists=true\nrequests_per_minute=6000\nrequest_burst=1000\nupstream_url=\"ws://{}\"",
      env.a.relay.addr
    ),
  );
  serve.ready();
  let (owner, cat, dog) = (Signer::new(11), Signer::new(12), Signer::new(13));
  let write = |writer: &Signer, n: usize, text: &str| {
    let mut event = writer.event(1, env.now, n, vec![]);
    event.content = Sensitive::new(text.into());
    writer.sign(&mut event);
    event
  };
  let list = |time: u64, member: &Event| {
    let mut tags = vec![vec!["d".into(), "friends".into()]];
    tags.push(vec!["title".into(), "sleeps".into()]);
    tags.push(vec!["p".into(), member.pubkey.to_hex()]);
    owner.event(30000, time, 0, tags)
  };
  let (from_cat, from_dog) = (
    write(&cat, 1, "a cat sleeps"),
    write(&dog, 2, "a dog sleeps"),
  );
  let first = list(env.now, &from_cat);
  let q = format!("in:a:30000:{}:friends", first.pubkey.to_hex());
  let mut socket = relay::dial(serve.ws_addr).unwrap();
  assert_eq!(serve.search(&q, 10, None).1["code"], "list_not_found");

  for event in [&from_cat, &from_dog, &first] {
    Relay::publish(&mut socket, event);
  }
  let only = |q: &str, expected: &Event| {
    wait("the list answers", || {
      let (_, body) = serve.search(q, 10, None);
      let hits = body["hits"].as_array()?;
      (hits.len() == 1 && hits[0]["event"]["id"] == json!(expected.id)).then_some(())
    });
  };
  only(&q, &from_cat);
  only(&format!("sleeps -{q}"), &from_dog);
  // The list has the word in its title, and is never a result itself.
  for q in ["sleeps", "sleeps kind:30000", "since:2000-01-01"] {
    let hits = serve.search(q, 10, None).1["hits"].clone();
    let kinds: Vec<_> = hits
      .as_array()
      .unwrap()
      .iter()
      .map(|hit| hit["event"]["kind"].clone())
      .collect();
    assert!(kinds.iter().all(|kind| kind == 1), "{q}: {kinds:?}");
  }

  let next = list(env.now + 1, &from_dog);
  Relay::publish(&mut socket, &next);
  only(&q, &from_dog);

  let address = format!("30000:{}:friends", next.pubkey.to_hex());
  let gone = owner.event(5, env.now + 2, 0, vec![vec!["a".into(), address]]);
  Relay::publish(&mut socket, &gone);
  wait("the list is gone", || {
    (serve.search(&q, 10, None).1["code"] == "list_not_found").then_some(())
  });
  let (status, _) = ingest.stop();
  assert_eq!(status.code(), Some(0));
}
