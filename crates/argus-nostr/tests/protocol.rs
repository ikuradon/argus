use std::{
  fs::File,
  io::{BufRead, BufReader},
  path::PathBuf,
};

use argus_nostr::{
  ClientMessage, Event, EventId, Filter, IdForm, NegClient, Pointer, Pubkey, RelayMessage,
  Sensitive, Signature, VerificationError,
};
use bech32::{Bech32, Hrp};
use negentropy::{Id, Negentropy, NegentropyStorageVector};
use secp256k1::{Keypair, Secp256k1, SecretKey};
use serde_json::json;
use sha2::{Digest, Sha256};

fn signed_event(created_at: u64, form: IdForm) -> Event {
  let secp = Secp256k1::new();
  let keypair = Keypair::from_secret_key(&secp, &SecretKey::from_byte_array([7; 32]).unwrap());
  let payload = (0u8..32).map(char::from).collect::<String>();
  let mut event = Event {
    id: EventId::from_bytes([0; 32]),
    pubkey: Pubkey::from_bytes(keypair.x_only_public_key().0.serialize()),
    created_at,
    kind: 1,
    tags: vec![vec!["fixture".into(), payload.clone()]],
    content: Sensitive::new(format!("{payload}\u{7f}\"\\\u{2028}⚡🍣😀")),
    sig: Signature::from_bytes([0; 64]),
  };
  event.id = event.compute_id_with(form);
  event.sig = Signature::from_bytes(
    secp
      .sign_schnorr_no_aux_rand(event.id.as_bytes(), &keypair)
      .to_byte_array(),
  );
  event
}

#[test]
fn canonical_controls_unicode_and_surrogate_pair_verify_in_both_forms() {
  const TAO: &str = r"\u0000\u0001\u0002\u0003\u0004\u0005\u0006\u0007\b\t\n\u000b\f\r\u000e\u000f\u0010\u0011\u0012\u0013\u0014\u0015\u0016\u0017\u0018\u0019\u001a\u001b\u001c\u001d\u001e\u001f";
  const LITERAL: &str = "\0\x01\x02\x03\x04\x05\x06\x07\\b\\t\\n\x0b\\f\\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f";
  let secp = Secp256k1::verification_only();
  for (form, controls, del) in [
    (IdForm::Tao, TAO, r"\u007f"),
    (IdForm::Nip01Literal, LITERAL, "\x7f"),
  ] {
    let event = signed_event(42, form);
    let expected = format!(
      "[0,\"{}\",42,1,[[\"fixture\",\"{controls}\"]],\"{controls}{del}\\\"\\\\\u{2028}⚡🍣😀\"]",
      event.pubkey.to_hex(),
    );
    assert_eq!(event.canonical_bytes(form), expected.as_bytes());
    assert_eq!(
      event.id,
      EventId::from_bytes(Sha256::digest(expected.as_bytes()).into())
    );
    let wire = ClientMessage::Event(event.clone())
      .to_json()
      .replace('😀', r"\ud83d\ude00");
    let ClientMessage::Event(decoded) = ClientMessage::from_json(&wire).unwrap() else {
      panic!("expected EVENT");
    };
    assert_eq!(decoded, event);
    assert_eq!(decoded.verify(&secp), Ok(form));
    let mut invalid = decoded;
    invalid.sig = Signature::from_bytes([0; 64]);
    assert_eq!(invalid.verify(&secp), Err(VerificationError::Signature));
    invalid.id = EventId::from_bytes([0; 32]);
    assert_eq!(invalid.verify(&secp), Err(VerificationError::Id));
  }
}

#[test]
fn malformed_unicode_and_duplicate_event_fields_are_rejected() {
  let frame = ClientMessage::Event(signed_event(42, IdForm::Tao)).to_json();
  for malformed in [r"\ud83d", r"\ude00", r"\ud83d\u0000", r"\uZZZZ"] {
    assert!(ClientMessage::from_json(&frame.replace('😀', malformed)).is_err());
  }
  assert!(ClientMessage::from_json(&frame.replace("\"kind\":1", "\"kind\":1,\"kind\":1")).is_err());
}

#[test]
fn filter_is_and_empty_lists_and_raw_tags() {
  let mut event = signed_event(42, IdForm::Tao);
  event.tags = vec![
    vec!["e".into(), "AbCd".into(), "ignored-third-value".into()],
    vec!["E".into(), "Root".into()],
    vec!["e".into()],
  ];
  let filter: Filter = serde_json::from_value(json!({
      "ids": [event.id], "authors": [event.pubkey], "kinds": [1],
      "since": 42, "until": 42, "#e": ["AbCd"], "#E": ["Root"], "limit": 0,
      "future_filter_key": true,
  }))
  .unwrap();
  assert!(filter.matches(&event));
  assert_eq!(filter.limit, Some(0));
  for change in [
    json!({"ids": []}),
    json!({"authors": []}),
    json!({"kinds": []}),
    json!({"#e": []}),
    json!({"#e": ["abcd"]}),
    json!({"#e": ["Root"]}),
    json!({"#e": ["ignored-third-value"]}),
    json!({"since": 43}),
    json!({"until": 41}),
    json!({"kinds": [20]}),
    json!({"ids": [EventId::from_bytes([1; 32])]}),
  ] {
    let mut changed = serde_json::to_value(&filter).unwrap();
    changed
      .as_object_mut()
      .unwrap()
      .extend(change.as_object().unwrap().clone());
    let changed: Filter = serde_json::from_value(changed).unwrap();
    assert!(!changed.matches(&event));
  }
}

#[test]
fn wire_messages_round_trip() {
  let id = Sensitive::new("sub".into());
  let note = Sensitive::new("fixture".into());
  let event = signed_event(42, IdForm::Tao);
  let filter = Filter::default();
  for message in [
    ClientMessage::Req(id.clone(), vec![filter.clone(), Filter::default()]),
    ClientMessage::Close(id.clone()),
    ClientMessage::Event(event.clone()),
    ClientMessage::Auth(event.clone()),
    ClientMessage::Count(id.clone(), vec![filter.clone()]),
    ClientMessage::NegOpen(id.clone(), filter, Sensitive::new(vec![0x61])),
    ClientMessage::NegMsg(id.clone(), Sensitive::new(vec![0x61])),
    ClientMessage::NegClose(id.clone()),
  ] {
    assert_eq!(
      ClientMessage::from_json(&message.to_json()).unwrap(),
      message
    );
  }
  for message in [
    RelayMessage::Event(id.clone(), event.clone()),
    RelayMessage::Eose(id.clone()),
    RelayMessage::Closed(id.clone(), note.clone()),
    RelayMessage::Notice(note.clone()),
    RelayMessage::Ok(event.id, true, note.clone()),
    RelayMessage::Auth(note.clone()),
    RelayMessage::Count(
      id.clone(),
      argus_nostr::Count {
        count: 3,
        approximate: None,
        limited: Some(false),
      },
    ),
    RelayMessage::NegMsg(id.clone(), Sensitive::new(vec![0x61])),
    RelayMessage::NegErr(id, note),
  ] {
    assert_eq!(
      RelayMessage::from_json(&message.to_json()).unwrap(),
      message
    );
  }
  for invalid in [
    r#"["REQ","id"]"#,
    r#"["CLOSE",2]"#,
    r#"["NEG-MSG","id","0g"]"#,
    r#"["CLOSE","id",0]"#,
  ] {
    assert!(ClientMessage::from_json(invalid).is_err());
  }
}

#[test]
fn nip19_checks_prefix_tlv_checksum_and_size() {
  let id = [9; 32];
  let encode = |hrp, data: &[u8]| bech32::encode::<Bech32>(Hrp::parse(hrp).unwrap(), data).unwrap();
  assert_eq!(
    encode("npub", &id).parse::<Pointer>().unwrap(),
    Pointer::Npub(Pubkey::from_bytes(id))
  );
  assert_eq!(
    encode("note", &id).parse::<Pointer>().unwrap(),
    Pointer::Note(EventId::from_bytes(id))
  );
  assert!(encode("note", &id[..31]).parse::<Pointer>().is_err());
  let mut tlv = vec![0, 32];
  tlv.extend(id);
  tlv.extend([1, 1, b'x']);
  assert!(matches!(
    encode("nprofile", &tlv).parse::<Pointer>().unwrap(),
    Pointer::Profile { .. }
  ));
  tlv.extend([3, 4, 0, 0, 0, 42]);
  assert!(matches!(
    encode("nevent", &tlv).parse::<Pointer>().unwrap(),
    Pointer::Event { kind: Some(42), .. }
  ));
  tlv.extend([0, 32]);
  assert!(encode("nevent", &tlv).parse::<Pointer>().is_err());
  let mut address = vec![0, 3, b'a', b':', b'b', 2, 32];
  address.extend(id);
  let kind = [3, 4, 0, 0, 0x75, 0x37];
  assert!(
    encode("naddr", &address).parse::<Pointer>().is_err(),
    "no kind"
  );
  address.extend(kind);
  let Pointer::Address { address: found, .. } = encode("naddr", &address).parse().unwrap() else {
    panic!("not an address")
  };
  assert_eq!(
    found.to_wire(),
    format!("30007:{}:a:b", Pubkey::from_bytes(id).to_hex())
  );
  address.extend(kind);
  assert!(
    encode("naddr", &address).parse::<Pointer>().is_err(),
    "twice"
  );
  assert!(
    bech32::encode::<bech32::Bech32m>(Hrp::parse("npub").unwrap(), &id)
      .unwrap()
      .parse::<Pointer>()
      .is_err()
  );
}

#[test]
fn negentropy_client_reports_both_sides() {
  let local = EventId::from_bytes([1; 32]);
  let remote = EventId::from_bytes([2; 32]);
  let mut client = NegClient::new([(42, local)], 0).unwrap();
  let mut storage = NegentropyStorageVector::new();
  storage
    .insert(42, Id::from_byte_array(*remote.as_bytes()))
    .unwrap();
  storage.seal().unwrap();
  let mut server = Negentropy::owned(storage, 0).unwrap();
  let request = client.start().unwrap();
  let response = client.receive(&server.reconcile(&request).unwrap());
  let round = response.unwrap();
  assert!(round.next.is_none());
  assert_eq!(round.local_only, vec![local]);
  assert_eq!(round.remote_only, vec![remote]);
}

#[test]
fn real_corpus_ids_and_signatures() {
  let required = std::env::var_os("ARGUS_REQUIRE_DATA").is_some();
  let default_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/eval");
  let root = std::env::var_os("ARGUS_EVAL_DATA").map_or(default_path, PathBuf::from);
  let path = root.join("events.jsonl.zst");
  let file = match File::open(path) {
    Ok(file) => file,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound && !required => {
      eprintln!("SKIP: local corpus is absent; run just check-data to require it");
      return;
    }
    Err(error) => panic!("cannot open corpus: {}", error.kind()),
  };
  let secp = Secp256k1::verification_only();
  let mut counts = [0; 4];
  let reader = BufReader::new(zstd::Decoder::new(file).expect("zstd decoder"));
  for line in reader.lines() {
    let Ok(line) = line else {
      panic!("cannot read corpus line");
    };
    let Ok(event) = Event::from_json(line.as_bytes(), argus_nostr::DEFAULT_INPUT_BYTES) else {
      counts[2] += 1;
      continue;
    };
    match event.verify(&secp) {
      Ok(IdForm::Tao) => counts[0] += 1,
      Ok(IdForm::Nip01Literal) => counts[1] += 1,
      Err(_) => counts[3] += 1,
    }
  }
  println!(
    "corpus: {} tao, {} literal, {} malformed, {} verification failures",
    counts[0], counts[1], counts[2], counts[3]
  );
  assert_eq!(counts[0] + counts[1], 200_000);
  assert_eq!(&counts[2..], &[0, 0]);
}

#[test]
#[ignore = "run via just check-strfry against the local Docker fork"]
fn strfry_tao_canonical_id_round_trip() {
  use std::{
    net::{SocketAddr, TcpStream},
    time::{Duration, SystemTime, UNIX_EPOCH},
  };
  let address: SocketAddr = std::env::var("ARGUS_STRFRY_ADDRESS")
    .expect("local strfry address")
    .parse()
    .expect("socket address");
  assert!(address.ip().is_loopback());
  let timeout = Duration::from_secs(10);
  let socket = TcpStream::connect_timeout(&address, timeout).expect("local strfry available");
  socket.set_read_timeout(Some(timeout)).unwrap();
  socket.set_write_timeout(Some(timeout)).unwrap();
  let (mut ws, _) =
    tungstenite::client(format!("ws://{address}"), socket).expect("strfry handshake");
  let event = signed_event(
    SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap()
      .as_secs(),
    IdForm::Tao,
  );
  let frame = ClientMessage::Event(event.clone())
    .to_json()
    .replace('😀', r"\ud83d\ude00");
  ws.send(tungstenite::Message::Text(frame.into())).unwrap();
  let response = ws.read().unwrap();
  assert!(
    matches!(RelayMessage::from_json(response.to_text().unwrap()).unwrap(), RelayMessage::Ok(id, true, _) if id == event.id)
  );
  let mut filter = Filter::default();
  filter.ids = Some(vec![event.id]);
  let request = ClientMessage::Req(Sensitive::new("fixture".into()), vec![filter]);
  ws.send(tungstenite::Message::Text(request.to_json().into()))
    .unwrap();
  let response = ws.read().unwrap();
  let RelayMessage::Event(_, returned) =
    RelayMessage::from_json(response.to_text().unwrap()).unwrap()
  else {
    panic!("expected stored event");
  };
  assert_eq!(event, returned);
  assert_eq!(
    returned.verify(&Secp256k1::verification_only()),
    Ok(IdForm::Tao)
  );
}

#[test]
fn negentropy_rejects_truncated_ranges_and_accepts_normal_completion() {
  let item = EventId::from_bytes([1; 32]);
  let version = negentropy::PROTOCOL_VERSION as u8;
  let mut client = NegClient::new([(42, item)], 0).unwrap();
  let request = client.start().unwrap();
  for suffix in [
    &[0x80][..],      // Unterminated timestamp.
    &[0],             // Missing prefix length.
    &[0, 1],          // Missing prefix bytes.
    &[0, 0],          // Missing mode.
    &[0, 0, 0x80],    // Unterminated mode.
    &[0, 0, 1, 0],    // Incomplete fingerprint.
    &[0, 0, 2],       // Missing ID count.
    &[0, 0, 2, 0x80], // Unterminated ID count.
    &[0, 0, 2, 1, 0], // Incomplete ID.
    &[0xff; 10],      // Overflowing timestamp.
  ] {
    let mut message = vec![version];
    message.extend_from_slice(suffix);
    assert!(client.receive(&message).is_err());
  }
  let mut storage = NegentropyStorageVector::new();
  storage
    .insert(42, Id::from_byte_array(*item.as_bytes()))
    .unwrap();
  storage.seal().unwrap();
  let mut server = Negentropy::owned(storage, 0).unwrap();
  let frame = server.reconcile(&request).unwrap();
  let result = client.receive(&frame).unwrap();
  assert!(result.next.is_none());
  assert!(result.local_only.is_empty() && result.remote_only.is_empty());
}

#[test]
fn event_and_auth_require_a_json_object() {
  let event = signed_event(42, IdForm::Tao);
  let event_array = json!([
    event.id,
    event.pubkey,
    event.created_at,
    event.kind,
    event.tags,
    event.content,
    event.sig
  ]);
  for frame in [json!(["EVENT", event_array]), json!(["AUTH", event_array])] {
    assert!(ClientMessage::from_json(&frame.to_string()).is_err());
  }
  assert!(RelayMessage::from_json(&json!(["EVENT", "fixture", event_array]).to_string()).is_err());
}

#[test]
fn oversized_wire_and_json_stop_before_decoding() {
  use argus_nostr::{JsonInputError, decode_json};
  use serde::{Deserialize, Deserializer};
  #[derive(Debug)]
  struct DecodeSpy;
  impl<'de> Deserialize<'de> for DecodeSpy {
    fn deserialize<D: Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
      panic!("oversized input reached deserialization")
    }
  }
  let frame = json!(["NOTICE", "x".repeat(4 * 1024 * 1024)])
    .to_string()
    .into_bytes();
  assert!(matches!(
    RelayMessage::from_wire(&frame, 1024),
    Err(JsonInputError::TooLarge)
  ));
  assert!(matches!(
    ClientMessage::from_wire(&frame, 1024),
    Err(JsonInputError::TooLarge)
  ));
  assert!(matches!(
    decode_json::<DecodeSpy>(&frame, 1024),
    Err(JsonInputError::TooLarge)
  ));
  // Invalid UTF-8 also returns the size error before attempting any parsing.
  let mut invalid_utf8 = frame.clone();
  invalid_utf8[0] = 0xff;
  assert!(matches!(
    RelayMessage::from_wire(&invalid_utf8, 1024),
    Err(JsonInputError::TooLarge)
  ));

  let small = br#"["NOTICE","fixture"]"#;
  assert!(RelayMessage::from_wire(small, small.len()).is_ok());
  assert!(matches!(
    RelayMessage::from_wire(small, small.len() - 1),
    Err(JsonInputError::TooLarge)
  ));
}

#[test]
fn peek_event_frame_reads_only_the_subscription_and_a_valid_id() {
  use argus_nostr::peek_event_frame;
  let id = "ab".repeat(32);
  let frame = |event: serde_json::Value| json!(["EVENT", "sub", event]).to_string();
  let peek = |text: String| peek_event_frame(text.as_bytes(), 4096);

  // What the strict decoder rejects, but whose routing fields are readable.
  let null_content = frame(json!({"id": id, "content": null, "kind": 5}));
  assert!(RelayMessage::from_wire(null_content.as_bytes(), 4096).is_err());
  let head = peek(null_content).unwrap();
  assert_eq!(head.subscription.expose(), "sub");
  assert_eq!(head.id, Some(id.parse().unwrap()));

  // Unreadable ids still identify the subscription but never an event.
  for event in [
    json!({"content": null}),
    json!({"id": 7}),
    json!({"id": "GH".repeat(32)}),
    json!({"id": "AB".repeat(31)}),
    json!({"id": "AB".repeat(33)}),
    json!({"id": "ab"}),
    json!([1]),
    json!(null),
    json!("text"),
  ] {
    let head = peek(frame(event)).unwrap();
    assert_eq!(head.subscription.expose(), "sub");
    assert_eq!(head.id, None);
  }
  // A duplicate `id` key is ambiguous.
  let duplicate = format!(r#"["EVENT","sub",{{"id":"{id}","id":"{id}"}}]"#);
  assert_eq!(peek(duplicate).unwrap().id, None);
  // Extra frame fields are not a plain EVENT frame.
  let extra = format!(r#"["EVENT","sub",{{"id":"{id}"}},1]"#);
  assert_eq!(peek(extra).unwrap().id, None);
  let missing = r#"["EVENT","sub"]"#.to_owned();
  assert_eq!(peek(missing).unwrap().id, None);

  // Other frames, other shapes and bad JSON are not isolated.
  for text in [
    json!(["EOSE", "sub"]).to_string(),
    json!(["NOTICE", "sub", {"id": id}]).to_string(),
    json!({"id": id}).to_string(),
    json!(["EVENT"]).to_string(),
    json!(["EVENT", 7, {"id": id}]).to_string(),
    json!([7, "sub", {"id": id}]).to_string(),
    format!(r#"["EVENT","sub",{{"id":"{id}""#),
    "not json".to_owned(),
  ] {
    assert_eq!(peek(text), None);
  }
  // The byte limit still applies.
  let big = frame(json!({"id": id, "content": "x".repeat(5000)}));
  assert_eq!(peek_event_frame(big.as_bytes(), 4096), None);
}

#[test]
fn peek_event_frame_requires_an_object_body_and_decodes_an_escaped_verb() {
  use argus_nostr::peek_event_frame;
  let id = "ab".repeat(32);
  let peek = |text: String| peek_event_frame(text.as_bytes(), 4096);

  // A sequence holding a parseable ID is not an event body: serde would read
  // it as a one-field struct, but the strict decoder rejects every non-object.
  for body in [
    format!(r#"["{id}"]"#),
    format!(r#"["{id}", 1, 2]"#),
    format!(r#""{id}""#),
  ] {
    let text = format!(r#"["EVENT","sub",{body}]"#);
    assert!(RelayMessage::from_wire(text.as_bytes(), 4096).is_err());
    assert_eq!(peek(text).unwrap().id, None, "{body}");
  }
  // Whitespace before the object is still an object.
  let spaced = format!(r#"["EVENT","sub", {{"id":"{id}","content":null}}]"#);
  assert_eq!(peek(spaced).unwrap().id, Some(id.parse().unwrap()));

  // The strict parser reads the verb as an owned string, so a JSON escape in
  // it is accepted; the fallback must agree.
  let valid = json!(["EVENT", "sub", signed_event(42, IdForm::Tao)]).to_string();
  let escaped = valid.replacen("EVENT", r"EV\u0045NT", 1);
  assert!(escaped.contains(r"\u0045"));
  assert!(RelayMessage::from_wire(escaped.as_bytes(), 1 << 16).is_ok());
  let malformed = format!(r#"["EV\u0045NT","sub",{{"id":"{id}","content":null}}]"#);
  assert!(RelayMessage::from_wire(malformed.as_bytes(), 4096).is_err());
  let head = peek(malformed).unwrap();
  assert_eq!(head.subscription.expose(), "sub");
  assert_eq!(head.id, Some(id.parse().unwrap()));
}

#[test]
// The kind 5 history walk moves its cursor by the `created_at` of every frame of a page, a frame
// the strict decoder rejects included, whenever that field can be read.
fn peek_event_frame_reads_a_valid_created_at() {
  use argus_nostr::peek_event_frame;
  let id = "ab".repeat(32);
  let frame = |event: serde_json::Value| json!(["EVENT", "sub", event]).to_string();
  let peek = |text: String| peek_event_frame(text.as_bytes(), 4096);

  let head = peek(frame(
    json!({"id": id, "content": null, "kind": 5, "created_at": 1_700_000_000u64}),
  ))
  .unwrap();
  assert_eq!(head.id, Some(id.parse().unwrap()));
  assert_eq!(head.created_at, Some(1_700_000_000));
  // Readable without a readable id, and the other way round.
  let head = peek(frame(json!({"id": 7, "created_at": 5}))).unwrap();
  assert_eq!((head.id, head.created_at), (None, Some(5)));
  // Raw text: `json!` cannot hold a number above u64::MAX without serde_json's
  // `arbitrary_precision`, which only some builds of the workspace enable.
  for created_at in ["null", "-1", "1.5", "\"5\"", "18446744073709551616"] {
    let head = peek(format!(
      r#"["EVENT","sub",{{"id":"{id}","created_at":{created_at}}}]"#
    ))
    .unwrap();
    assert_eq!(head.id, Some(id.parse().unwrap()));
    assert_eq!(head.created_at, None, "{created_at}");
  }
  assert_eq!(peek(frame(json!({"id": id}))).unwrap().created_at, None);
  // A duplicate `created_at` key is ambiguous; a non-object body has none.
  let duplicate = format!(r#"["EVENT","sub",{{"id":"{id}","created_at":1,"created_at":2}}]"#);
  assert_eq!(peek(duplicate).unwrap().created_at, None);
  assert_eq!(peek(frame(json!([1]))).unwrap().created_at, None);
  let extra = format!(r#"["EVENT","sub",{{"id":"{id}","created_at":1}},1]"#);
  assert_eq!(peek(extra).unwrap().created_at, None);
}

#[test]
// A relay can store an event whose `id` and `sig` are uppercase hex: its hash is right, so the
// relay accepts it and lists the ID in NEG, but NIP-01 requires lowercase and the strict decoder
// rejects the frame. The peek still has to name the event, so it can be isolated on its own.
fn peek_event_frame_reads_an_id_in_any_hex_case_as_the_lowercase_id() {
  use argus_nostr::{EventId, peek_event_frame};
  let event = signed_event(42, IdForm::Tao);
  let lower = event.id.to_hex();
  let upper = lower.to_ascii_uppercase();
  let mixed: String = lower
    .chars()
    .enumerate()
    .map(|(i, c)| {
      if i % 2 == 0 {
        c.to_ascii_uppercase()
      } else {
        c
      }
    })
    .collect();
  let fixed = "aB".repeat(32);
  for (id, expected) in [
    (upper, event.id),
    (mixed, event.id),
    (fixed, EventId::from_bytes([0xab; 32])),
  ] {
    assert!(id != id.to_ascii_lowercase(), "no uppercase digit");
    // The strict ID type and the strict decoder keep rejecting it.
    assert!(id.parse::<EventId>().is_err());
    // The signature in uppercase too, as the relay stored it, and in lowercase: the uppercase
    // `id` alone is enough for the strict decoder to reject the event.
    for sig in [event.sig.to_hex().to_ascii_uppercase(), event.sig.to_hex()] {
      let mut raw = serde_json::to_value(&event).unwrap();
      raw["id"] = json!(id);
      raw["sig"] = json!(sig);
      assert!(Event::from_json(raw.to_string().as_bytes(), 4096).is_err());
      let frame = json!(["EVENT", "sub", raw]).to_string();
      assert!(RelayMessage::from_wire(frame.as_bytes(), 4096).is_err());
      let head = peek_event_frame(frame.as_bytes(), 4096).unwrap();
      assert_eq!(head.subscription.expose(), "sub");
      assert!(head.id == Some(expected), "peek did not read the id");
      assert_eq!(head.created_at, Some(event.created_at));
    }
  }
}

#[test]
// Two `id` keys are ambiguous whatever their case spelling, and an escaped digit is decoded before
// the case is folded, as the strict parser would read it.
fn peek_event_frame_keeps_its_rules_for_duplicate_and_escaped_ids() {
  use argus_nostr::{EventId, peek_event_frame};
  let lower = "ab".repeat(32);
  let upper = lower.to_ascii_uppercase();
  let mixed = "aB".repeat(32);
  let peek = |text: String| peek_event_frame(text.as_bytes(), 4096);

  for (first, second) in [
    (&upper, &lower),
    (&lower, &upper),
    (&upper, &mixed),
    (&mixed, &mixed),
  ] {
    let text = format!(r#"["EVENT","sub",{{"id":"{first}","id":"{second}"}}]"#);
    assert!(RelayMessage::from_wire(text.as_bytes(), 4096).is_err());
    assert!(peek(text).unwrap().id.is_none(), "duplicate id keys");
  }

  // `\u0041` is `A`: the digit is uppercase once decoded, so the strict decoder rejects it, and the
  // peek reads the lowercase ID.
  let escaped = format!(r#"{}{}"#, r"\u0041", &lower[1..]);
  let text = format!(r#"["EVENT","sub",{{"id":"{escaped}","content":null}}]"#);
  assert!(RelayMessage::from_wire(text.as_bytes(), 4096).is_err());
  let id = format!("a{}", &lower[1..]).parse::<EventId>().unwrap();
  assert!(peek(text).unwrap().id == Some(id), "escaped digit");
  // An escape that does not decode to a hex digit is still no ID.
  let text = format!(r#"["EVENT","sub",{{"id":"\u0047{}"}}]"#, &lower[1..]);
  assert!(peek(text).unwrap().id.is_none());
}

#[test]
fn normalized_filters_ignore_list_order_and_repeats() {
  let parse = |text: &str| serde_json::from_str::<argus_nostr::Filter>(text).unwrap();
  let a = parse(r##"{"kinds":[7,1,1],"#t":["b","a","b"],"search":"x"}"##);
  let b = parse(r##"{"kinds":[1,7],"#t":["a","b"],"search":"x"}"##);
  assert_ne!(a, b);
  assert_eq!(a.normalized(), b.normalized());
  assert_ne!(
    a.normalized(),
    parse(r##"{"kinds":[1],"#t":["a","b"],"search":"x"}"##).normalized()
  );
}
