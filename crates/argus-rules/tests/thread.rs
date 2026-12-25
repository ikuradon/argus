use std::collections::BTreeSet;

use argus_nostr::{Event, EventId, Pubkey, Sensitive, Signature};
use argus_rules::thread_tags;

fn tag(values: &[&str]) -> Vec<String> {
  values.iter().map(|v| (*v).to_owned()).collect()
}

fn event(kind: u16, tags: Vec<Vec<String>>) -> Event {
  Event {
    id: EventId::from_bytes([1; 32]),
    pubkey: Pubkey::from_bytes([2; 32]),
    kind,
    created_at: 7,
    tags,
    content: Sensitive::new("synthetic".into()),
    sig: Signature::from_bytes([0; 64]),
  }
}

fn refs(values: BTreeSet<Sensitive<String>>) -> Vec<String> {
  values
    .into_iter()
    .map(|value| value.expose().clone())
    .collect()
}

#[test]
fn nip10_nip22_nip28_tag_conventions() {
  let root = EventId::from_bytes([3; 32]).to_hex();
  let middle = EventId::from_bytes([4; 32]).to_hex();
  let reply = EventId::from_bytes([5; 32]).to_hex();
  let p = Pubkey::from_bytes([8; 32]).to_hex();

  let marked = event(
    1,
    vec![
      tag(&["e", &reply, "", "reply"]),
      tag(&["e", &middle, "", "mention"]),
      tag(&["e", &root, "", "root"]),
      tag(&["p", &p]),
    ],
  );
  let thread = thread_tags(&marked);
  assert_eq!(refs(thread.root), [format!("e:{root}")]);
  assert_eq!(refs(thread.reply_to), [format!("e:{reply}")]);
  assert_eq!(
    refs(thread.mention),
    [format!("e:{middle}"), format!("p:{p}")]
  );

  let direct = event(1, vec![tag(&["e", &root, "", "root"])]);
  assert_eq!(refs(thread_tags(&direct).reply_to), [format!("e:{root}")]);

  let old = event(
    1,
    vec![
      tag(&["e", &root]),
      tag(&["e", &middle]),
      tag(&["e", &reply]),
    ],
  );
  assert_eq!(refs(thread_tags(&old).root), [format!("e:{root}")]);
  assert_eq!(refs(thread_tags(&old).reply_to), [format!("e:{reply}")]);
  assert_eq!(refs(thread_tags(&old).mention), [format!("e:{middle}")]);

  let addr = format!("0:{p}:");
  let comment = event(
    1111,
    vec![
      tag(&["A", addr.trim_end_matches(':')]),
      tag(&["E", &root]),
      tag(&["I", "https://example.invalid"]),
      tag(&["e", &reply]),
      tag(&["a", &addr]),
      tag(&["i", "urn:fixture:parent"]),
      tag(&["P", &p]),
    ],
  );
  let thread = thread_tags(&comment);
  assert_eq!(thread.root.len(), 3);
  assert_eq!(thread.reply_to.len(), 3);
  assert!(refs(thread.root).contains(&format!("a:{addr}")));
  assert_eq!(refs(thread.mention), [format!("p:{p}")]);

  let channel = event(
    42,
    vec![
      tag(&["e", &root, "", "root"]),
      tag(&["e", &reply, "", "reply"]),
    ],
  );
  assert_eq!(refs(thread_tags(&channel).root), [format!("e:{root}")]);
  assert_eq!(refs(thread_tags(&channel).reply_to), [format!("e:{reply}")]);
  assert!(
    thread_tags(&event(42, vec![tag(&["e", &root, "", "root"])]))
      .reply_to
      .is_empty()
  );
}
