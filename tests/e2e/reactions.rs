//! Reactions, reposts, zaps and replies counted from a real relay up to the index.

use super::*;

/// The reaction fields of `id` in the index.
fn counts(url: &str, id: EventId) -> [u64; 4] {
  let output = std::process::Command::new("curl")
    .args(["--silent", "--noproxy", "*"])
    .arg(format!("{url}/argus-events/_doc/{}", id.to_hex()))
    .output()
    .unwrap();
  let doc: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
  ["likes", "reposts", "zaps", "replies"]
    .map(|field| doc["_source"][field].as_u64().unwrap_or_default())
}

fn to(id: EventId) -> Vec<Vec<String>> {
  vec![vec!["e".into(), id.to_hex()]]
}

/// A zap receipt signed by `wallet` for a request of `signer`.
fn zap(wallet: &Signer, signer: &Signer, time: u64, nonce: usize, post: EventId) -> Event {
  let request = signer.event(9734, time, nonce, to(post));
  let mut tags = to(post);
  tags.push(vec![
    "description".into(),
    serde_json::to_string(&request).unwrap(),
  ]);
  wallet.event(9735, time, nonce, tags)
}

#[test]
fn reactions_are_counted_from_the_past_and_live_without_naming_anyone() {
  let mut env = Fixture::new(1, 10_000, 10_000).with_opensearch();
  let secret = "5e".repeat(32);
  let folder = tempfile::tempdir().unwrap();
  let file = folder.path().join("reaction-secret");
  std::fs::write(&file, format!("{secret}\n")).unwrap();

  let (author, wallet) = (Signer::new(30), Signer::new(31));
  let people: Vec<_> = (40..47).map(Signer::new).collect();
  // Within the window of the start (30 days), before what the lane reads again (3 days).
  let at = env.now - 20 * 86_400;
  let post = author.event(1, at, 1, vec![]);
  let quiet = author.event(1, at, 2, vec![]);
  let mut reactions: Vec<_> = people
    .iter()
    .enumerate()
    .map(|(n, person)| person.event(7, at + 10 * n as u64, 100 + n, to(post.id)))
    .collect();
  let mut dislike = people[0].event(7, at + 5, 200, to(quiet.id));
  dislike.content = argus_nostr::Sensitive::new("-".into());
  people[0].sign(&mut dislike);
  reactions.extend([
    dislike,
    // The same person twice, the author, and one second full of reactions to an unknown post.
    people[1].event(7, at + 200, 201, to(post.id)),
    author.event(7, at + 200, 202, to(post.id)),
    people[2].event(6, at + 200, 203, to(post.id)),
    zap(&wallet, &people[3], at + 200, 204, post.id),
    zap(&wallet, &people[4], at + 200, 205, post.id),
  ]);
  let nowhere = EventId::from_bytes([9; 32]);
  reactions.extend((0..12).map(|n| people[n % 7].event(7, at + 100, 300 + n, to(nowhere))));
  let reply = people[5].event(1, at + 300, 400, to(post.id));
  let noise: Vec<_> = (0..12)
    .map(|n| author.event(1, at + 400 + n, 500 + n as usize, vec![]))
    .collect();
  for events in [
    &vec![post.clone(), quiet.clone(), reply.clone()],
    &noise,
    &reactions,
  ] {
    env.a.relay.import(events, true);
  }

  // The oldest ones cannot be read, a full page of them: the walk goes past.
  let broken: Vec<_> = (0..12)
    .map(|n| people[n % 7].event(7, at - 100 - n as u64, 700 + n, to(quiet.id)))
    .collect();
  let below: Vec<_> = (0..3)
    .map(|n| Signer::new(50 + n).event(7, at - 500, 800 + n as usize, to(post.id)))
    .collect();
  env.a.relay.import(&broken, true);
  env.a.relay.import(&below, true);
  for event in &broken {
    env.a.proxy.corrupt(event.id);
  }

  let options = json!({"reactions_poll_seconds": 1, "reactions_past_page_millis": 20});
  // Pages of ten, so that the past takes several.
  let start = |env: &Fixture| env.start(&[(A, &env.a, 1000, 10)], options.clone());
  // The posts first, as in a running deployment; then the counting is switched on.
  let mut ingest = start(&env);
  wait("the posts are stored", || {
    env.snapshot().filter(|s| s.ids(A).len() == 15)
  });
  let (status, _) = ingest.stop();
  assert_eq!(status.code(), Some(0));
  env.settings(&format!(
    "[reactions]\nenabled = true\nsecret_file = {:?}",
    file.to_str().unwrap()
  ));
  let mut ingest = start(&env);
  let url = env.opensearch_url().to_owned();
  wait("the past is counted", || {
    (counts(&url, post.id) == [10, 1, 2, 1]).then_some(())
  });
  assert_eq!(counts(&url, quiet.id), [0; 4]);

  // Live: a new reaction, then one taken back at the relay.
  let mut socket = env.a.relay.socket();
  let live = people[6].event(7, env.now, 600, to(quiet.id));
  Relay::publish(&mut socket, &live);
  wait("a new reaction is counted", || {
    (counts(&url, quiet.id) == [1, 0, 0, 0]).then_some(())
  });
  let back = people[6].event(5, env.now, 601, to(live.id));
  Relay::publish(&mut socket, &back);
  wait("a reaction taken back is not", || {
    (counts(&url, quiet.id) == [0; 4]).then_some(())
  });
  let (status, _) = ingest.stop();
  assert_eq!(status.code(), Some(0));

  // A restart goes on where it was and changes nothing.
  let mut ingest = start(&env);
  std::thread::sleep(std::time::Duration::from_secs(4));
  assert_eq!(counts(&url, post.id), [10, 1, 2, 1]);
  let (status, _) = ingest.stop();
  assert_eq!(status.code(), Some(0));
  let told = serde_json::to_string(&ingest.logs()).unwrap() + &env.metrics();
  assert!(env.metrics().contains("argus_ingest_reactions_total"));
  assert!(!told.contains(&secret), "the secret is printed");
  for event in reactions.iter().chain(&broken).chain(&below).chain([&live]) {
    assert!(!told.contains(&event.pubkey.to_hex()) && !told.contains(&event.id.to_hex()));
  }
}
