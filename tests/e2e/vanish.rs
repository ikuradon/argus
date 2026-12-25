//! Requests to vanish (NIP-62): the dry run counts, `apply` removes for good.

use super::*;

const PUBLIC: &str = "wss://search.example.com/";

fn vanish(signer: &Signer, time: u64, nonce: usize, relays: &[&str]) -> Event {
  let tags = relays
    .iter()
    .map(|relay| vec!["relay".into(), (*relay).into()])
    .collect();
  signer.event(62, time, nonce, tags)
}

fn os_ids(url: &str) -> BTreeSet<String> {
  let get = |path: &str| {
    let output = std::process::Command::new("curl")
      .args(["--silent", "--fail", "--noproxy", "*"])
      .arg(format!("{url}/{path}"))
      .output()
      .unwrap();
    assert!(output.status.success());
    serde_json::from_slice::<Value>(&output.stdout).unwrap_or(Value::Null)
  };
  get("argus-events/_refresh");
  get("argus-events/_search?size=1000&_source=false")["hits"]["hits"]
    .as_array()
    .unwrap()
    .iter()
    .map(|hit| hit["_id"].as_str().unwrap().to_owned())
    .collect()
}

#[test]
fn a_request_to_vanish_is_counted_first_and_then_honoured_for_good() {
  let mut env = Fixture::new(2, 10_000, 10_000).with_opensearch();
  let other = env.b.as_ref().unwrap();
  let (everywhere, here, elsewhere, stays) = (
    Signer::new(21),
    Signer::new(22),
    Signer::new(23),
    Signer::new(24),
  );
  let at = env.now - 1000;
  let posts = |signer: &Signer, from: usize| -> Vec<Event> {
    let mut events: Vec<_> = (0..4)
      .map(|n| signer.event(1, at + n as u64, from + n, vec![]))
      .collect();
    events.push(signer.event(0, at, from + 9, vec![]));
    events
  };
  let (gone, gone_here) = (posts(&everywhere, 100), posts(&here, 200));
  let (kept, bystander) = (posts(&elsewhere, 300), posts(&stays, 400));
  let later = everywhere.event(1, at + 500, 150, vec![]);
  // Many old requests, so that the full read takes more than one page.
  let mut requests = vec![
    vanish(&everywhere, at + 100, 1, &["ALL_RELAYS"]),
    vanish(
      &here,
      at + 100,
      2,
      &["wss://relay.example.org", "WSS://Search.Example.com:443"],
    ),
    vanish(&elsewhere, at + 100, 3, &["wss://relay.example.org"]),
  ];
  requests.extend((0..12).map(|n| {
    vanish(
      &elsewhere,
      at - 10 * n as u64,
      10 + n,
      &["wss://relay.example.org"],
    )
  }));
  for events in [
    &gone,
    &gone_here,
    &kept,
    &bystander,
    &vec![later.clone()],
    &requests,
  ] {
    env.a.relay.import(events, true);
  }
  // The second source has some of the same posts, and no request.
  other.relay.import(&gone[..2], true);
  let all: BTreeSet<_> = [&gone, &gone_here, &kept, &bystander]
    .into_iter()
    .flat_map(|events| ids(events))
    .chain([later.id])
    .collect();
  let left: BTreeSet<_> = ids(&kept)
    .union(&ids(&bystander))
    .copied()
    .chain([later.id])
    .collect();

  env.settings(&format!(
    "[vanish]\nmode = \"dry_run\"\nown_urls = [{PUBLIC:?}]"
  ));
  let options = json!({"vanish_poll_seconds": 1});
  let sources = |env: &Fixture| -> Ingest {
    let b = env.b.as_ref().unwrap();
    env.start(
      &[(A, &env.a, 1000, 100), (B, b, 1000, 100)],
      options.clone(),
    )
  };
  // A request nobody can read, older than the others: what lies below it is still read.
  let unreadable = vanish(&stays, at - 5, 40, &["ALL_RELAYS"]);
  env.a.relay.import(std::slice::from_ref(&unreadable), true);
  env.a.proxy.corrupt(unreadable.id);
  let mut ingest = sources(&env);
  wait("every post is stored", || {
    env.snapshot().filter(|s| s.ids(A) == all)
  });
  ingest.advance(60);
  // The posts may still have been on their way at the first read; it is repeated every second,
  // but only a full read reports, so ask for one by starting again.
  let (status, _) = ingest.stop();
  assert_eq!(status.code(), Some(0));
  let mut ingest = sources(&env);
  let report = ingest.logged(0, "vanish_dry_run", |f| {
    // Whichever source is read last reports the whole; an unchanged report is not repeated.
    f["authors_honoured"] == 2 && f["requests_other"] == 13
  });
  assert_eq!(report["requests_all_relays"], 1);
  assert_eq!(report["requests_own"], 1);
  assert_eq!(report["requests_other"], 13);
  assert_eq!(
    (&report["events"], &report["largest_author_events"]),
    (&json!(10), &json!(5))
  );
  assert_eq!(report["authors_with_events"], 2);
  assert_eq!(
    env.snapshot().unwrap().ids(A),
    all,
    "a dry run removes nothing"
  );
  assert!(
    env
      .metrics()
      .contains("argus_ingest_vanish_pending_events 10")
  );
  assert!(
    env
      .meta_copy()
      .read()
      .unwrap()
      .vanished()
      .unwrap()
      .is_empty()
  );
  let (status, _) = ingest.stop();
  assert_eq!(status.code(), Some(0));

  env.replace_setting("dry_run", "apply");
  let mut ingest = sources(&env);
  wait("the posts of who vanished are gone", || {
    (env.snapshot().unwrap().ids(A) == left).then_some(())
  });
  let url = env.opensearch_url().to_owned();
  let hex: BTreeSet<_> = left.iter().map(EventId::to_hex).collect();
  wait("they are gone from the index", || {
    (os_ids(&url) == hex).then_some(())
  });
  // Neither a republished post, another source nor a comparison brings one back.
  let old = everywhere.event(1, at + 50, 160, vec![]);
  let new = everywhere.event(1, env.now, 161, vec![]);
  Relay::publish(&mut env.a.relay.socket(), &old);
  Relay::publish(&mut env.a.relay.socket(), &new);
  env.has(&new, A);
  let run = ingest.sync(B, at - 100, env.now);
  assert_complete(&mut ingest, &run);
  // A request that arrives while ingest runs.
  let last = vanish(&stays, env.now, 5, &["ALL_RELAYS"]);
  Relay::publish(&mut env.a.relay.socket(), &last);
  let expected: BTreeSet<_> = ids(&kept).into_iter().chain([later.id, new.id]).collect();
  wait("the live request is honoured", || {
    (env
      .snapshot()
      .unwrap()
      .documents()
      .into_keys()
      .collect::<BTreeSet<_>>()
      == expected)
      .then_some(())
  });
  let (status, _) = ingest.stop();
  assert_eq!(status.code(), Some(0));
  let log = serde_json::to_string(&ingest.logs()).unwrap();
  for signer_event in [&gone[0], &gone_here[0], &bystander[0]] {
    assert!(
      !log.contains(&signer_event.pubkey.to_hex()),
      "the log names an author"
    );
  }

  // Off again: what was honoured stays in force.
  env.replace_setting("apply", "off");
  let mut ingest = sources(&env);
  let run = ingest.sync(A, at - 100, env.now);
  assert_complete(&mut ingest, &run);
  assert_eq!(
    env
      .snapshot()
      .unwrap()
      .documents()
      .into_keys()
      .collect::<BTreeSet<_>>(),
    expected
  );
}
