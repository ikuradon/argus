use std::cell::RefCell;
use std::time::Duration;

use argus_minos::{Decision, Judge, Observer, Pipeline, SizeLimits};
use argus_nostr::{
  DEFAULT_INPUT_BYTES, Event, EventId, IdForm, JsonInputError, Pubkey, Sensitive, Signature,
};
use argus_proto::{
  Annotation, Annotations, Rejection, SourceId, SourcedEvent, Verdict, Version, Via,
};
use argus_rules::{Batch, Denylist, ExclusionReason, IndexOp, Input, MetaOp, Operation, State};
use secp256k1::{Keypair, Secp256k1, SecretKey};
use serde_json::json;

fn fixture(kind: u16, created_at: u64, content: &str, form: IdForm) -> SourcedEvent {
  let secp = Secp256k1::new();
  let keypair = Keypair::from_secret_key(&secp, &SecretKey::from_byte_array([5; 32]).unwrap());
  let mut event = Event {
    id: EventId::from_bytes([0; 32]),
    pubkey: Pubkey::from_bytes(keypair.x_only_public_key().0.serialize()),
    kind,
    created_at,
    content: Sensitive::new(content.into()),
    tags: vec![vec!["-".into()]],
    sig: Signature::from_bytes([0; 64]),
  };
  event.id = event.compute_id_with(form);
  event.sig = Signature::from_bytes(
    secp
      .sign_schnorr_no_aux_rand(event.id.as_bytes(), &keypair)
      .to_byte_array(),
  );
  SourcedEvent {
    version: Version,
    event,
    source_id: SourceId::new("test".into()),
    received_at: 10,
    acquisition_started_at: None,
    via: Via::Live,
    exact_id: false,
  }
}

fn denied_list(pubkey: Pubkey) -> Denylist {
  Denylist::parse(
    &serde_json::to_vec(&json!({"source": "synthetic", "pubkeys": [pubkey]})).unwrap(),
  )
  .unwrap()
}

fn expect_rejection(verdict: Verdict, wanted: Rejection) {
  assert!(
    matches!(verdict, Verdict::Reject { reason, version, .. } if reason == wanted && version != 0)
  );
}

#[test]
fn initial_checks_and_kind_five_exception() {
  let sample = fixture(1, 10, "abc", IdForm::Tao);
  let denied = Pipeline::standard(
    DEFAULT_INPUT_BYTES,
    SizeLimits::default(),
    denied_list(sample.event.pubkey),
  );
  let clean = Pipeline::standard(
    DEFAULT_INPUT_BYTES,
    SizeLimits::default(),
    Denylist::default(),
  );
  expect_rejection(
    denied.evaluate(sample.clone(), 10, &()).unwrap().verdict,
    Rejection::Denied,
  );
  assert_eq!(
    clean.evaluate(sample.clone(), 10, &()).unwrap().verdict,
    Verdict::Accept
  );
  assert_ne!(denied.version(), clean.version());

  let deletion = fixture(5, 10, "abc", IdForm::Tao);
  assert_eq!(
    denied.evaluate(deletion.clone(), 10, &()).unwrap().verdict,
    Verdict::Accept
  );
  assert_eq!(
    clean
      .evaluate(fixture(1, 910, "", IdForm::Tao), 10, &())
      .unwrap()
      .verdict,
    Verdict::Accept
  );
  expect_rejection(
    denied
      .evaluate(fixture(5, 911, "", IdForm::Tao), 10, &())
      .unwrap()
      .verdict,
    Rejection::Future,
  );
  expect_rejection(
    denied
      .evaluate(fixture(4, 10, "", IdForm::Tao), 10, &())
      .unwrap()
      .verdict,
    Rejection::Kind,
  );

  for limits in [
    SizeLimits {
      content_bytes: 2,
      ..SizeLimits::default()
    },
    SizeLimits {
      tags: 0,
      ..SizeLimits::default()
    },
    SizeLimits {
      event_bytes: 1,
      ..SizeLimits::default()
    },
  ] {
    let small = Pipeline::standard(
      DEFAULT_INPUT_BYTES,
      limits,
      denied_list(sample.event.pubkey),
    );
    expect_rejection(
      small.evaluate(sample.clone(), 10, &()).unwrap().verdict,
      Rejection::Size,
    );
    // The size policy does not apply to a deletion request.
    assert_eq!(
      small.evaluate(deletion.clone(), 10, &()).unwrap().verdict,
      Verdict::Accept
    );
    assert_ne!(small.version(), denied.version());
  }

  let mut bad = fixture(4, 911, "", IdForm::Tao);
  bad.event.sig = Signature::from_bytes([0; 64]);
  expect_rejection(
    denied.evaluate(bad.clone(), 10, &()).unwrap().verdict,
    Rejection::Signature,
  );
  bad.event.id = EventId::from_bytes([0; 32]);
  expect_rejection(
    denied.evaluate(bad, 10, &()).unwrap().verdict,
    Rejection::Id,
  );
}

struct ContentClass(u64);

impl Judge for ContentClass {
  fn name(&self) -> &'static str {
    "content_class"
  }
  fn version(&self) -> u64 {
    self.0
  }
  fn judge(&self, input: &SourcedEvent, _: u64) -> Decision {
    let len = input.event.content.expose().len();
    let class = if len < 10 { "short" } else { "long" };
    Decision::Annotate(Annotations::from([(
      "content_class".into(),
      Annotation::Label(Sensitive::new(class.into())),
    )]))
  }
}

#[derive(Default)]
struct Recorded {
  forms: RefCell<Vec<IdForm>>,
  judges: RefCell<Vec<&'static str>>,
}

impl Observer for Recorded {
  fn verified(&self, form: IdForm) {
    self.forms.borrow_mut().push(form);
  }
  fn judged(&self, judge: &'static str, _: Duration) {
    self.judges.borrow_mut().push(judge);
  }
}

#[test]
fn annotations_chain_version_and_exclusions_reach_the_operations() {
  let pipeline = || {
    Pipeline::standard(
      DEFAULT_INPUT_BYTES,
      SizeLimits::default(),
      Denylist::default(),
    )
  };
  let first = pipeline().with_judge(ContentClass(1));
  assert_ne!(
    first.version(),
    pipeline().with_judge(ContentClass(2)).version()
  );
  assert_eq!(
    first.version(),
    pipeline().with_judge(ContentClass(1)).version()
  );

  let recorder = Recorded::default();
  let accepted = first
    .evaluate(
      fixture(1, 10, "abc\x0b", IdForm::Nip01Literal),
      10,
      &recorder,
    )
    .unwrap();
  assert_eq!(recorder.forms.take(), vec![IdForm::Nip01Literal]);
  assert_eq!(
    recorder.judges.take(),
    vec![
      "authenticity",
      "future",
      "size",
      "kind",
      "denied",
      "content_class"
    ]
  );
  let future = first
    .evaluate(fixture(1, 911, "abc", IdForm::Tao), 10, &recorder)
    .unwrap();
  assert_eq!(recorder.forms.take(), vec![IdForm::Tao]);
  assert_eq!(recorder.judges.take(), vec!["authenticity", "future"]);

  let committed = State::default();
  let mut batch = Batch::new(&committed);
  batch.apply(Input::Judged(&accepted), 10);
  batch.apply(Input::Judged(&future), 10);
  let ops = batch.into_operations();
  assert!(
    ops
      .iter()
      .any(|op| matches!(op, Operation::Index(IndexOp::Put(doc))
        if doc.judge_version == first.version()
        && doc.annotations["content_class"] == Annotation::Label(Sensitive::new("short".into()))))
  );
  assert!(ops.iter().any(
    |op| matches!(op, Operation::Meta(MetaOp::Exclusion { exclusion: Some(ex), .. })
        if ex.reason == ExclusionReason::Future && ex.judge_version == first.version()
        && ex.reversible && ex.until == Some(11))
  ));
}

fn sign_fixture(event: &mut Event) {
  let secp = Secp256k1::new();
  let keypair = Keypair::from_secret_key(&secp, &SecretKey::from_byte_array([5; 32]).unwrap());
  event.id = event.compute_id();
  event.sig = Signature::from_bytes(
    secp
      .sign_schnorr_no_aux_rand(event.id.as_bytes(), &keypair)
      .to_byte_array(),
  );
}

#[test]
fn authenticated_policy_size_limits_record_reversible_exclusions_and_version() {
  let limits = SizeLimits::default();
  let pipeline = Pipeline::standard(DEFAULT_INPUT_BYTES, limits, Denylist::default());
  let recorder = Recorded::default();
  let body = fixture(1, 10, &"x".repeat(limits.content_bytes), IdForm::Tao);
  let mut tags = fixture(1, 10, "", IdForm::Tao);
  tags.event.tags = vec![vec!["-".into()]; limits.tags];
  sign_fixture(&mut tags.event);
  let mut wire = fixture(1, 10, "", IdForm::Tao);
  wire.event.tags = vec![vec!["t".into(), String::new()]];
  let overhead = serde_json::to_vec(&wire.event).unwrap().len();
  wire.event.tags[0][1] = "x".repeat(limits.event_bytes - overhead);
  sign_fixture(&mut wire.event);
  assert_eq!(
    serde_json::to_vec(&wire.event).unwrap().len(),
    limits.event_bytes
  );

  let mut longer_body = body.clone();
  longer_body.event.content = Sensitive::new("x".repeat(limits.content_bytes + 1));
  let mut more_tags = tags.clone();
  more_tags.event.tags.push(vec!["-".into()]);
  let mut longer_wire = wire.clone();
  longer_wire.event.tags[0][1].push('x');
  for (valid, mut oversized) in [(body, longer_body), (tags, more_tags), (wire, longer_wire)] {
    assert_eq!(
      pipeline
        .evaluate(valid.clone(), 10, &recorder)
        .unwrap()
        .verdict,
      Verdict::Accept
    );
    recorder.judges.take();
    assert_eq!(recorder.forms.take(), vec![IdForm::Tao]);

    sign_fixture(&mut oversized.event);
    let id = oversized.event.id;
    let rejected = pipeline.evaluate(oversized, 10, &recorder).unwrap();
    expect_rejection(rejected.verdict.clone(), Rejection::Size);
    assert_eq!(
      recorder.judges.take(),
      vec!["authenticity", "future", "size"]
    );
    assert_eq!(recorder.forms.take(), vec![IdForm::Tao]);
    let committed = State::default();
    let mut batch = Batch::new(&committed);
    batch.apply(Input::Judged(&rejected), 10);
    assert!(matches!(
        batch.into_operations().as_slice(),
        [Operation::Meta(MetaOp::Exclusion { id: excluded_id, exclusion: Some(exclusion) })]
            if *excluded_id == id && exclusion.reason == ExclusionReason::Size
            && exclusion.reversible && exclusion.until.is_none()
            && exclusion.judge_version == pipeline.version()
    ));
  }
}

/// Three events of `kind`, each above exactly one of the default policy limits.
fn above_each_policy_limit(kind: u16) -> [SourcedEvent; 3] {
  let limits = SizeLimits::default();
  let body = fixture(kind, 10, &"x".repeat(limits.content_bytes + 1), IdForm::Tao);
  let mut tags = fixture(kind, 10, "", IdForm::Tao);
  tags.event.tags = vec![vec!["-".into()]; limits.tags + 1];
  sign_fixture(&mut tags.event);
  let mut wire = fixture(kind, 10, "", IdForm::Tao);
  wire.event.tags = vec![vec!["t".into(), "x".repeat(limits.event_bytes)]];
  sign_fixture(&mut wire.event);

  let bytes = |input: &SourcedEvent| serde_json::to_vec(&input.event).unwrap().len();
  assert!(body.event.tags.len() <= limits.tags && bytes(&body) <= limits.event_bytes);
  assert!(tags.event.content.expose().is_empty() && bytes(&tags) <= limits.event_bytes);
  assert!(wire.event.tags.len() <= limits.tags && bytes(&wire) > limits.event_bytes);
  [body, tags, wire]
}

#[test]
fn a_deletion_request_is_limited_only_by_the_absolute_input_limit() {
  let pipeline = Pipeline::standard(
    DEFAULT_INPUT_BYTES,
    SizeLimits::default(),
    Denylist::default(),
  );
  let recorder = Recorded::default();
  for deletion in above_each_policy_limit(5) {
    let bytes = serde_json::to_vec(&deletion.event).unwrap().len();
    assert_eq!(
      pipeline
        .evaluate(deletion.clone(), 10, &recorder)
        .unwrap()
        .verdict,
      Verdict::Accept
    );
    assert_eq!(recorder.judges.take(), vec!["authenticity", "future"]);

    // One byte under the absolute limit it needs, it is refused before any judge.
    let tight = SizeLimits {
      content_bytes: 0,
      tags: 0,
      event_bytes: 0,
      kind3_event_bytes: 0,
    };
    let exact = Pipeline::standard(bytes, tight, Denylist::default());
    assert_eq!(
      exact.evaluate(deletion.clone(), 10, &()).unwrap().verdict,
      Verdict::Accept
    );
    let short = Pipeline::standard(bytes - 1, tight, Denylist::default());
    assert_eq!(
      short.evaluate(deletion, 10, &recorder).map(|_| ()),
      Err(JsonInputError::TooLarge)
    );
    assert!(recorder.judges.take().is_empty());
  }
  for note in above_each_policy_limit(1) {
    expect_rejection(
      pipeline.evaluate(note, 10, &()).unwrap().verdict,
      Rejection::Size,
    );
  }
}

/// A judge that says it checks deletions, or not, and nothing else.
struct Flagged(bool);

impl Judge for Flagged {
  fn name(&self) -> &'static str {
    "flagged"
  }
  fn version(&self) -> u64 {
    1
  }
  fn checks_deletions(&self) -> bool {
    self.0
  }
  fn judge(&self, _: &SourcedEvent, _: u64) -> Decision {
    Decision::Accept
  }
}

/// The version of the default pipeline (empty denylist) while the size policy still applied to
/// deletion requests.
const VERSION_WITH_SIZE_CHECKED_DELETIONS: u64 = 0xf1f3_eb1f_9489_5df1;

#[test]
fn the_pipeline_version_changes_with_the_size_policy_for_deletions() {
  let pipeline = || {
    Pipeline::standard(
      DEFAULT_INPUT_BYTES,
      SizeLimits::default(),
      Denylist::default(),
    )
  };
  assert_ne!(
    pipeline().with_judge(Flagged(true)).version(),
    pipeline().with_judge(Flagged(false)).version()
  );
  // A stored size exclusion of the older pipeline must not match, so that it is fetched again.
  assert_ne!(pipeline().version(), VERSION_WITH_SIZE_CHECKED_DELETIONS);
}

#[test]
fn absolute_input_limit_precedes_id_calculation_and_journaling() {
  let valid = fixture(1, 10, "abc", IdForm::Tao);
  let cap = serde_json::to_vec(&valid.event).unwrap().len();
  let limits = SizeLimits {
    content_bytes: 3,
    event_bytes: cap,
    ..SizeLimits::default()
  };
  let pipeline = Pipeline::standard(cap, limits, Denylist::default()).with_judge(ContentClass(1));
  let recorder = Recorded::default();
  assert_eq!(
    pipeline
      .evaluate(valid.clone(), 10, &recorder)
      .unwrap()
      .verdict,
    Verdict::Accept
  );
  recorder.forms.take();
  recorder.judges.take();

  let mut oversized = valid;
  oversized.event.content = Sensitive::new("abcd".into());
  assert_eq!(serde_json::to_vec(&oversized.event).unwrap().len(), cap + 1);
  let committed = State::default();
  let mut batch = Batch::new(&committed);
  let outcome = pipeline
    .evaluate(oversized, 10, &recorder)
    .map(|judged| batch.apply(Input::Judged(&judged), 10));
  assert_eq!(outcome, Err(JsonInputError::TooLarge));
  assert!(recorder.judges.take().is_empty());
  assert!(recorder.forms.take().is_empty());
  assert!(batch.into_operations().is_empty());
}

#[test]
fn tampered_id_above_policy_limit_cannot_create_a_shared_exclusion() {
  let mut oversized = fixture(1, 10, &"x".repeat(4096), IdForm::Tao);
  oversized.event.id = EventId::from_bytes([0; 32]);
  let limits = SizeLimits {
    content_bytes: 3,
    ..SizeLimits::default()
  };
  let pipeline = Pipeline::standard(DEFAULT_INPUT_BYTES, limits, Denylist::default());
  let recorder = Recorded::default();
  let rejected = pipeline.evaluate(oversized, 10, &recorder).unwrap();
  expect_rejection(rejected.verdict.clone(), Rejection::Id);
  assert_eq!(recorder.judges.take(), vec!["authenticity"]);
  assert!(recorder.forms.take().is_empty());
  // A copy that fails the ID check records nothing, not even a per-source `Invalid` under
  // the ID it claims, and not when it is an exact-ID reply either.
  let mut exact = rejected.clone();
  exact.sourced.exact_id = true;
  for judged in [&rejected, &exact] {
    let state = State::default();
    let mut batch = Batch::new(&state);
    batch.apply(Input::Judged(judged), 10);
    assert!(batch.into_operations().is_empty());
  }
}

/// A follow list (kind 3) has its own whole-event limit and no tag-count limit: a list of 10,000
/// `p` tags (about 0.75 MB) is accepted, one byte over `kind3_event_bytes` is not, and the limit
/// is part of the version.
#[test]
fn follow_lists_have_their_own_byte_limit() {
  let limits = SizeLimits::default();
  let input = 1_310_720;
  let pipeline = Pipeline::standard(input, limits, Denylist::default());
  let mut list = fixture(3, 10, "", IdForm::Tao);
  list.event.tags = (0..10_000)
    .map(|n| vec!["p".into(), format!("{n:064x}")])
    .collect();
  sign_fixture(&mut list.event);
  assert!(list.event.tags.len() > limits.tags);
  assert!(serde_json::to_vec(&list.event).unwrap().len() > limits.event_bytes);
  assert_eq!(
    pipeline.evaluate(list.clone(), 10, &()).unwrap().verdict,
    Verdict::Accept
  );
  // Exactly at the limit is accepted, one byte more is not.
  let mut wire = fixture(3, 10, "", IdForm::Tao);
  wire.event.tags = vec![vec!["p".into(), String::new()]];
  let overhead = serde_json::to_vec(&wire.event).unwrap().len();
  wire.event.tags[0][1] = "x".repeat(limits.kind3_event_bytes - overhead);
  sign_fixture(&mut wire.event);
  assert_eq!(
    pipeline.evaluate(wire.clone(), 10, &()).unwrap().verdict,
    Verdict::Accept
  );
  wire.event.tags[0][1].push('x');
  sign_fixture(&mut wire.event);
  expect_rejection(
    pipeline.evaluate(wire, 10, &()).unwrap().verdict,
    Rejection::Size,
  );
  // A post of the same size is over event_bytes.
  let mut post = list;
  post.event.kind = 1;
  sign_fixture(&mut post.event);
  expect_rejection(
    pipeline.evaluate(post, 10, &()).unwrap().verdict,
    Rejection::Size,
  );
  let smaller = Pipeline::standard(
    input,
    SizeLimits {
      kind3_event_bytes: 512 * 1024,
      ..limits
    },
    Denylist::default(),
  );
  assert_ne!(smaller.version(), pipeline.version());
}
