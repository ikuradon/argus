use argus_query::{GRAMMAR_VERSION, parse};
use proptest::prelude::*;
use serde_json::{Value, json};

#[test]
fn shared_vectors() {
  let vectors: Value =
    serde_json::from_str(include_str!("../../../tests/query-vectors.json")).unwrap();
  assert_eq!(vectors["grammar_version"], GRAMMAR_VERSION);
  for vector in vectors["valid"].as_array().unwrap() {
    let input = vector["q"].as_str().unwrap();
    let parsed = parse(input).unwrap_or_else(|error| panic!("{input:?}: {error:?}"));
    assert_eq!(json!(parsed.ast), vector["ast"], "{input:?}");
    assert_eq!(parsed.canonical(), vector["canonical"], "{input:?}");
    assert_eq!(json!(parsed.warnings), vector["warnings"], "{input:?}");
    assert_eq!(
      json!(parsed.unknown_operators),
      vector
        .get("unknown_operators")
        .cloned()
        .unwrap_or(json!([])),
      "{input:?}"
    );
    let reparsed = parse(parsed.canonical()).unwrap();
    assert_eq!(json!(parsed.ast), json!(reparsed.ast));
    assert_eq!(parsed.canonical(), reparsed.canonical());
  }
  for vector in vectors["invalid"].as_array().unwrap() {
    let input = vector["q"].as_str().unwrap();
    let error = parse(input).expect_err(input);
    assert_eq!(json!(error.code), vector["code"], "{input:?}");
    assert_eq!(json!(error.span), vector["span"], "{input:?}");
  }
}

#[test]
fn character_operator_leaf_and_normal_form_budgets() {
  for c in ['a', '猫', '🍣'] {
    assert!(parse(&c.to_string().repeat(255)).is_ok());
    assert!(parse(&c.to_string().repeat(256)).is_ok());
    assert_eq!(
      parse(&c.to_string().repeat(257)).unwrap_err().code,
      "query_too_long"
    );
  }
  for n in [7, 8] {
    assert!(parse(&"kind:1 ".repeat(n)).is_ok());
  }
  assert_eq!(
    parse(&"kind:1 ".repeat(9)).unwrap_err().code,
    "too_many_operators"
  );
  assert_eq!(
    parse(&"domain:x ".repeat(9)).unwrap_err().code,
    "too_many_operators"
  );
  assert!(parse(&"a ".repeat(32)).is_ok());
  assert_eq!(parse(&"a ".repeat(33)).unwrap_err().code, "too_many_terms");
  assert_eq!(
    parse(&"㍿".repeat(256)).unwrap_err().code,
    "normalized_query_too_long"
  );
  let domain = format!(
    "site:{}.{}.{}.org",
    "é".repeat(42),
    "é".repeat(42),
    "é".repeat(42)
  );
  let q = format!("{domain} {}", "a".repeat(255 - domain.chars().count()));
  assert_eq!(parse(&q).unwrap_err().code, "canonical_query_too_long");
}

proptest! {
    #[test]
    fn arbitrary_utf8_has_a_precise_error_or_stable_normal_form(input in any::<String>()) {
        match parse(&input) {
            Ok(parsed) => {
                let second = parse(parsed.canonical()).unwrap();
                prop_assert_eq!(json!(parsed.ast), json!(second.ast));
                prop_assert_eq!(parsed.canonical(), second.canonical());
            }
            Err(error) => {
                prop_assert!(input.is_char_boundary(error.span.start));
                prop_assert!(input.is_char_boundary(error.span.end));
                prop_assert!(error.span.start <= error.span.end);
            }
        }
    }

    /// Add-ons C: the Gmail forms and synonyms, glued or spaced, have a precise error or a stable
    /// normal form whose AST is the same.
    #[test]
    fn gmail_tokens_have_a_precise_error_or_stable_normal_form(
        tokens in prop::collection::vec(
            (
                prop::sample::select(vec![
                    "a", "猫", "|", "AND", "OR", "{", "}", "(", ")", "-", "+", "AROUND", "3", "\"x y\"",
                    "author:x", "tag:#a", "Has:photos", "colour:red", "newer_than:2d", "a|b", "}x", "：",
                    "https://example.com", "~2", "by：ab", "BEFORE", "-AROUND", "nost*", "*", "t:abc*",
                    "ab*", "\"OR\"", "similar:abababababababababababababababababababababababababababababababab",
                ]),
                prop::bool::ANY,
            ),
            1..12,
        )
    ) {
        let input: String = tokens
            .iter()
            .map(|(token, spaced)| if *spaced { format!("{token} ") } else { (*token).to_owned() })
            .collect();
        match parse(&input) {
            Ok(parsed) => {
                let second = parse(parsed.canonical())
                    .unwrap_or_else(|error| panic!("{input:?} -> {:?}: {error:?}", parsed.canonical()));
                prop_assert_eq!(json!(parsed.ast), json!(second.ast), "{:?}", input);
                prop_assert_eq!(parsed.canonical(), second.canonical());
            }
            Err(error) => {
                prop_assert!(input.is_char_boundary(error.span.start));
                prop_assert!(input.is_char_boundary(error.span.end));
                prop_assert!(error.span.start <= error.span.end);
                prop_assert!(error.span.end <= input.len());
            }
        }
    }

    #[test]
    fn generated_valid_expressions_round_trip(words in prop::collection::vec("[a-z]{1,8}", 1..5)) {
        let input = format!("({}) -odd", words.join(" OR "));
        let parsed = parse(&input).unwrap();
        let second = parse(parsed.canonical()).unwrap();
        prop_assert_eq!(json!(parsed.ast), json!(second.ast));
    }
}

#[test]
fn query_vectors_live_v2() {
  let parsed = parse("(猫 OR 犬) live:true mode:keyword").unwrap();
  assert_eq!(
    json!(parsed.ast)["children"][1]["predicate"],
    json!({"type":"live","value":true})
  );
  assert_eq!(parsed.canonical(), "(猫 OR 犬) live:true mode:keyword");
  // A modifier written in an OR branch applies to the whole query (it is not a branch itself).
  let branch = parse("foo OR bar live:true").unwrap();
  assert_eq!(branch.live, Some(true));
  assert_eq!(branch.canonical(), "foo OR bar live:true");
  assert_eq!(
    parse("猫 OR 犬 sort:relevance").unwrap().sort,
    Some(argus_query::Sort::Relevance)
  );
  assert_eq!(
    json!(parse("猫 live:false").unwrap().ast)["children"][1]["predicate"],
    json!({"type":"live","value":false})
  );
  for (q, code, start, end) in [
    ("猫 live:", "invalid_live_value", 9, 9),
    ("猫 live:\"true\"", "invalid_live_value", 9, 15),
    ("猫 live:猫", "invalid_live_value", 9, 12),
    ("foo OR live:true", "invalid_live_placement", 7, 16),
    ("猫 -live:true", "invalid_live_placement", 5, 14),
    ("猫 live:true live:false", "invalid_live_placement", 14, 24),
    ("live:true", "positive_required", 0, 9),
  ] {
    let error = parse(q).expect_err(q);
    assert_eq!(
      (error.code, error.span.start, error.span.end),
      (code, start, end),
      "{q}"
    );
  }
}

/// The modifiers of grammar 4 reach `ParsedQuery`; the other values of their keys do not.
#[test]
fn modifier_fields_v4() {
  for (q, spam, nsfw) in [
    ("猫 include:spam nsfw:false", true, Some(false)),
    ("猫 include:\"spam\" nsfw:true", true, Some(true)),
    ("(猫 OR 犬 include:spam) nsfw:\"false\"", true, Some(false)),
    ("猫 include:bots", false, None),
    ("猫 include:Spam", false, None),
    ("猫", false, None),
  ] {
    let parsed = parse(q).unwrap();
    assert_eq!((parsed.include_spam, parsed.nsfw), (spam, nsfw), "{q}");
  }
  let all = parse("猫 include:spam nsfw:true sort:relevance offset:20 live:false").unwrap();
  assert_eq!(
    (all.include_spam, all.nsfw, all.sort, all.offset, all.live),
    (
      true,
      Some(true),
      Some(argus_query::Sort::Relevance),
      Some(20),
      Some(false)
    )
  );
  // `live:` is retired (warned); the other modifiers are not.
  assert_eq!(
    json!(all.warnings).to_string().matches("ignored_").count(),
    1
  );
  assert!(json!(all.warnings).to_string().contains("ignored_live"));
}

/// Add-ons C: synonyms are read as their canonical key and value, so the AST and the canonical
/// text show only the canonical form.
#[test]
fn synonyms_are_canonical() {
  let hex = "ab".repeat(32);
  let event = "cd".repeat(32);
  let cases = [
    (format!("author:{hex}"), format!("from:{hex}")),
    (format!("by:{hex}"), format!("from:{hex}")),
    (
      "by:alice@example.com".into(),
      "from:alice@example.com".into(),
    ),
    ("author:example.com".into(), "from:_@example.com".into()),
    (format!("mentions:{hex}"), format!("to:{hex}")),
    (
      "mentions:bob@example.com".into(),
      "to:bob@example.com".into(),
    ),
    ("tag:nostr".into(), "t:nostr".into()),
    ("tag:#nostr".into(), "t:nostr".into()),
    ("hashtag:nostr".into(), "t:nostr".into()),
    ("hashtag:#nostr".into(), "t:nostr".into()),
    ("hashtag:##nostr".into(), "t:#nostr".into()),
    ("t:#nostr".into(), "t:#nostr".into()),
    ("猫 after:2026-12-01".into(), "猫 since:2026-12-01".into()),
    ("猫 before:2026-12-01".into(), "猫 until:2026-12-01".into()),
    ("猫 after:-3h".into(), "猫 since:-3h".into()),
    ("猫 before:-2w".into(), "猫 until:-2w".into()),
    (
      "猫 after:2026-12-20T10:00+09:00".into(),
      "猫 since:2026-12-20T10:00:00+09:00".into(),
    ),
    (
      "猫 before:2026-12-20T01:00:30Z".into(),
      "猫 until:2026-12-20T01:00:30Z".into(),
    ),
    ("猫 has:images".into(), "猫 has:image".into()),
    ("猫 has:photo".into(), "猫 has:image".into()),
    ("猫 has:photos".into(), "猫 has:image".into()),
    ("猫 has:picture".into(), "猫 has:image".into()),
    ("猫 has:pictures".into(), "猫 has:image".into()),
    ("猫 has:videos".into(), "猫 has:video".into()),
    ("猫 has:movie".into(), "猫 has:video".into()),
    ("猫 has:movies".into(), "猫 has:video".into()),
    ("猫 has:link".into(), "猫 has:url".into()),
    ("猫 has:links".into(), "猫 has:url".into()),
    ("猫 is:replies".into(), "猫 is:reply".into()),
    ("猫 -is:replies".into(), "猫 -is:reply".into()),
    ("猫 is:bots".into(), "猫 is:bot".into()),
    ("猫 -is:bot".into(), "猫 -is:bot".into()),
    ("猫 sort:new".into(), "猫 sort:newest".into()),
    ("猫 sort:latest".into(), "猫 sort:newest".into()),
    ("猫 sort:recent".into(), "猫 sort:newest".into()),
    ("猫 sort:relevant".into(), "猫 sort:relevance".into()),
    ("猫 sort:score".into(), "猫 sort:relevance".into()),
    ("猫 lang:ja".into(), "猫 language:ja".into()),
    // keys in any ASCII case, and a full-width colon after a key
    (format!("From:{hex}"), format!("from:{hex}")),
    (format!("FROM:{hex}"), format!("from:{hex}")),
    (format!("Author:{hex}"), format!("from:{hex}")),
    ("猫 Has:image".into(), "猫 has:image".into()),
    ("猫 SORT:latest".into(), "猫 sort:newest".into()),
    ("T:nostr".into(), "t:nostr".into()),
    (format!("from：{hex}"), format!("from:{hex}")),
    (format!("by：{hex}"), format!("from:{hex}")),
    ("猫 Since：2026-12-01".into(), "猫 since:2026-12-01".into()),
    ("tag：#nostr".into(), "t:nostr".into()),
    (format!("thread:{event}"), format!("thread:{event}")),
  ];
  for (input, canonical) in cases {
    let parsed = parse(&input).unwrap_or_else(|error| panic!("{input:?}: {error:?}"));
    assert_eq!(parsed.canonical(), canonical, "{input:?}");
    assert!(parsed.warnings.is_empty(), "{input:?}");
    assert!(parsed.unknown_operators.is_empty(), "{input:?}");
    assert_eq!(
      json!(parsed.ast),
      json!(parse(&canonical).unwrap().ast),
      "{input:?}"
    );
  }
}

/// A synonym negates and counts like its key, and refuses bad values like its key.
#[test]
fn synonyms_negate_count_and_refuse_like_their_key() {
  let hex = "ab".repeat(32);
  let negated = parse(&format!("猫 -author:{hex}")).unwrap();
  assert_eq!(negated.canonical(), format!("猫 -from:{hex}"));
  assert_eq!(
    json!(negated.ast)["children"][1],
    json!({"type": "not", "child": {"type": "predicate", "predicate": {"type": "from", "value": {"type": "pubkey", "value": hex}}}})
  );
  assert!(negated.unknown_operators.is_empty());
  assert!(parse("猫 tag:a tag:b tag:c tag:d tag:e tag:f tag:g tag:h").is_ok());
  assert_eq!(
    parse("猫 tag:a tag:b tag:c tag:d tag:e tag:f tag:g tag:h tag:i")
      .unwrap_err()
      .code,
    "too_many_operators"
  );
  // modifiers stay modifiers under their synonyms
  assert!(parse("猫 sort:latest t:a t:b t:c t:d t:e t:f t:g t:h").is_ok());
  assert_eq!(
    parse("猫 OR sort:latest").unwrap_err().code,
    "invalid_sort_placement"
  );
  for (input, code, start, end) in [
    ("猫 author:nobody", "invalid_value", 4, 17),
    ("猫 before:2026-13-01", "invalid_date", 4, 21),
    ("猫 has:gif", "invalid_value", 4, 11),
    ("猫 tag:#", "invalid_value", 4, 9),
    ("猫 is:replied", "invalid_value", 4, 14),
    ("猫 sort:best", "invalid_value", 4, 13),
  ] {
    let error = parse(input).expect_err(input);
    assert_eq!(error.code, code, "{input:?}");
    assert_eq!(
      json!(error.span),
      json!({"start": start, "end": end}),
      "{input:?}"
    );
  }
}

/// A synonym, a key in capitals or a full-width colon with no value stays a word as before add-ons
/// C (prose such as `By: name`); the keys known before keep their errors (`from: x`).
#[test]
fn new_key_forms_without_a_value_stay_words() {
  for input in [
    "x By: foo",
    "Tag: foo",
    "After: 2026",
    "Author:",
    "To: x",
    "Is: x",
    "from： x",
    "x mentions: y",
  ] {
    let parsed = parse(input).unwrap_or_else(|error| panic!("{input:?}: {error:?}"));
    assert_eq!(parsed.canonical(), input, "{input:?}");
    assert!(parsed.warnings.is_empty(), "{input:?}");
  }
  assert_eq!(parse("x from: foo").unwrap_err().code, "syntax");
  assert_eq!(parse("x lang: ja").unwrap_err().code, "syntax");
  assert_eq!(parse("x by:\"a b\"").unwrap_err().code, "invalid_value");
}

/// Add-ons C: a word that looks like an operator of an unknown key stays a word, with the
/// warning `unknown_operator`, its key, the span of the key and colon, and a suggestion.
#[test]
fn unknown_operators_warn_and_stay_words() {
  let parsed = parse("猫 -form:hogehoge").unwrap();
  assert_eq!(parsed.canonical(), "猫 -form:hogehoge");
  assert_eq!(
    json!(parsed.ast)["children"][1],
    json!({"type": "not", "child": {"type": "predicate", "predicate": {"type": "word", "value": "form:hogehoge"}}})
  );
  assert_eq!(parsed.warnings, ["unknown_operator"]);
  assert_eq!(
    json!(parsed.unknown_operators),
    json!([{"key": "form", "span": {"start": 5, "end": 10}, "suggestion": "from"}])
  );
  for (input, key, start, suggestion) in [
    ("colour:red", "colour", 0, None),
    ("猫 autor:x", "autor", 4, Some("from")),
    ("猫 Autor:x", "Autor", 4, Some("from")),
    ("猫 mension:x", "mension", 4, Some("mention")),
    ("猫 hashtags:x", "hashtags", 4, Some("t")),
    ("猫 tags:x", "tags", 4, Some("t")),
    ("猫 lnag:ja", "lnag", 4, Some("language")),
    ("猫 sice:2026-12-01", "sice", 4, Some("since")),
    ("猫 befor:2026-12-01", "befor", 4, Some("until")),
    ("猫 user:x", "user", 4, None),
    ("Re:ゼロ", "Re", 0, None),
    ("猫 snake_case:x", "snake_case", 4, None),
    // short keys: only two letters swapped
    ("猫 ot:x", "ot", 4, Some("to")),
    ("猫 si:x", "si", 4, Some("is")),
    ("猫 No:3", "No", 4, None),
    ("猫 id:x", "id", 4, None),
    ("猫 at:x", "at", 4, None),
    ("猫 it:x", "it", 4, None),
    ("猫 bye:x", "bye", 4, None),
  ] {
    let parsed = parse(input).unwrap_or_else(|error| panic!("{input:?}: {error:?}"));
    assert_eq!(parsed.canonical(), input, "{input:?}");
    assert_eq!(parsed.warnings, ["unknown_operator"], "{input:?}");
    let expected = json!([{"key": key, "span": {"start": start, "end": start + key.len() + 1}}]);
    let mut expected = expected;
    if let Some(suggestion) = suggestion {
      expected[0]["suggestion"] = json!(suggestion);
    }
    assert_eq!(json!(parsed.unknown_operators), expected, "{input:?}");
  }
  // no key is planned now
  // all of them, in input order; the warning once
  let many = parse("a:b ab:c (cd:e OR -ef:g)").unwrap();
  assert_eq!(many.warnings, ["unknown_operator"]);
  assert_eq!(
    many
      .unknown_operators
      .iter()
      .map(|unknown| unknown.key.as_str())
      .collect::<Vec<_>>(),
    ["ab", "cd", "ef"]
  );
  // with an ignored key, both warnings
  assert_eq!(
    parse("猫 colour:red domain:x").unwrap().warnings,
    ["ignored_domain", "unknown_operator"]
  );
}

/// Not operator-like: URLs, NIP-21 URIs, times, emoji shortcodes, one letter, digits, an empty
/// value, a quote, a non-ASCII key.
#[test]
fn unknown_operator_warning_skips_urls_and_other_words() {
  for input in [
    "https://example.com/a:b",
    "猫 -https://example.com",
    "http://example.com",
    "ftp://example.com",
    "nostr:npub1example",
    "NOSTR:nevent1example",
    "12:30",
    ":smile:",
    "a:b",
    "x2:y",
    "colour:",
    "猫 -colour:",
    "\"colour:red\"",
    "色:赤",
    "colour：red",
    "abcdefghijklmnopqrstu:x",
  ] {
    let parsed = parse(input).unwrap_or_else(|error| panic!("{input:?}: {error:?}"));
    assert!(parsed.warnings.is_empty(), "{input:?}");
    assert!(parsed.unknown_operators.is_empty(), "{input:?}");
  }
  // twenty letters still count
  assert_eq!(
    parse("abcdefghijklmnopqrst:x").unwrap().warnings,
    ["unknown_operator"]
  );
}

/// Add-ons C, Gmail style: each form is read as its canonical form and counts like it.
#[test]
fn gmail_forms_are_canonical() {
  let cases = [
    ("ビール | ワイン", "ビール OR ワイン"),
    ("a | b | c", "a OR b OR c"),
    ("(a | b) c", "(a OR b) c"),
    ("a|b", "a|b"),
    ("a |b", "a |b"),
    ("a| b", "a| b"),
    ("a AND b", "a b"),
    ("a AND -b AND (c OR d)", "a -b (c OR d)"),
    ("a and b or c", "a and b or c"),
    ("ANDROID AND a", "ANDROID a"),
    ("{猫 犬}", "猫 OR 犬"),
    ("{猫 犬} 写真", "(猫 OR 犬) 写真"),
    ("写真 -{猫 犬}", "写真 -(猫 OR 犬)"),
    ("{猫 OR 犬 | 鳥}", "猫 OR 犬 OR 鳥"),
    ("{猫}", "猫"),
    ("{t:a t:b} x", "(t:a OR t:b) x"),
    ("{\"a b\" c} x", "(\"a b\" OR c) x"),
    ("{(a b) c}", "a b OR c"),
    ("a{b} }c} {d}", "a{b} }c} d"),
    ("東京 AROUND 3 タワー", "\"東京 タワー\"~3"),
    ("猫 東京 AROUND 10 タワー", "猫 \"東京 タワー\"~10"),
    ("\"東京\" AROUND 2 +タワー", "\"東京 タワー\"~2"),
    ("WALK AROUND here", "WALK AROUND here"),
    ("WALK AROUND 3x", "WALK AROUND 3x"),
    ("a AROUND b", "a AROUND b"),
    ("a around 3 b", "a around 3 b"),
    ("+猫", "\"猫\""),
    ("+\"a b\"", "\"a b\""),
    ("-+猫 犬", "-\"猫\" 犬"),
    ("+ a", "+ a"),
    ("a+b", "a+b"),
    ("猫 newer_than:2d", "猫 since:-2d"),
    ("猫 newer_than:3w", "猫 since:-3w"),
    ("猫 newer_than:1m", "猫 since:-30d"),
    ("猫 older_than:1y", "猫 until:-365d"),
    ("猫 older_than:10Y", "猫 until:-3650d"),
    ("猫 -newer_than:2d", "猫 -since:-2d"),
  ];
  for (input, canonical) in cases {
    let parsed = parse(input).unwrap_or_else(|error| panic!("{input:?}: {error:?}"));
    assert_eq!(parsed.canonical(), canonical, "{input:?}");
    assert_eq!(
      json!(parsed.ast),
      json!(parse(canonical).unwrap().ast),
      "{input:?}"
    );
  }
}

/// The Gmail forms count like their canonical forms: `|` like `OR`, braces like parentheses
/// and an OR between each two terms, `AROUND n` like `~n`; `AND` and `+` count nothing.
#[test]
fn gmail_forms_count_like_their_canonical_forms() {
  for (input, canonical) in [
    ("a | b | c | d | e | f", "a OR b OR c OR d OR e OR f"),
    ("{a b c d e} x", "(a OR b OR c OR d OR e) x"),
    ("{a b c} -d kind:1", "(a OR b OR c) -d kind:1"),
    (
      "a AROUND 2 b kind:1 kind:1 kind:1 kind:1 kind:1",
      "\"a b\"~2 kind:1 kind:1 kind:1 kind:1 kind:1",
    ),
    ("a AND b AND c AND d AND e AND f AND g", "a b c d e f g"),
    ("+a +b +c +d +e +f", "\"a\" \"b\" \"c\" \"d\" \"e\" \"f\""),
    (
      "x newer_than:1d older_than:1y kind:1 t:a t:b",
      "x since:-1d until:-365d kind:1 t:a t:b",
    ),
  ] {
    let gmail = parse(input).map(|parsed| parsed.canonical().to_owned());
    let plain = parse(canonical).map(|parsed| parsed.canonical().to_owned());
    match (&gmail, &plain) {
      (Ok(a), Ok(b)) => assert_eq!(a, b, "{input:?}"),
      (Err(a), Err(b)) => assert_eq!(a.code, b.code, "{input:?}"),
      _ => panic!("{input:?}: {gmail:?} but {canonical:?}: {plain:?}"),
    }
  }
  assert!(parse("a | b | c | d | e | f | g | h | i").is_ok());
  assert_eq!(
    parse("a | b | c | d | e | f | g | h | i | j")
      .unwrap_err()
      .code,
    "too_many_operators"
  );
  assert!(parse("{a b c d e f g h} x").is_ok());
  // a group with no parentheses in the canonical form does not count its braces
  for (input, ok) in [
    ("{kind:1 kind:2 kind:3}", true),
    ("{a b c d e f g h i}", true),
    ("{a b c d e f g h i j}", false),
    ("x OR {kind:1 kind:2}", true),
    ("{{a b} c d e f g h i}", true),
    ("({a b c d e f g h})", true),
    ("-{a b c d e f g} x", true),
    ("-{a b c d e f g h} x", false),
    ("-{a b c} x", true),
    ("x {kind:1 kind:2 kind:3 kind:4 kind:5 kind:6}", false),
  ] {
    let canonical = parse(input).map(|parsed| parsed.canonical().to_owned());
    assert_eq!(canonical.is_ok(), ok, "{input:?}: {canonical:?}");
    if let Ok(canonical) = canonical {
      assert!(parse(&canonical).is_ok(), "{canonical:?}");
    }
  }
  assert_eq!(
    parse("{a b c d e f g h i} x").unwrap_err().code,
    "too_many_operators"
  );
  assert_eq!(
    parse("x {kind:1 kind:2 kind:3 kind:4 kind:5 kind:6}")
      .unwrap_err()
      .code,
    "too_many_operators"
  );
}

#[test]
fn gmail_forms_refuse_other_shapes() {
  for (input, code, start, end) in [
    ("| a", "syntax", 0, 1),
    ("a |", "syntax", 2, 3),
    ("a | | b", "syntax", 4, 5),
    ("|", "syntax", 0, 1),
    ("AND a", "syntax", 0, 3),
    ("a AND", "syntax", 2, 5),
    ("a AND OR b", "syntax", 2, 5),
    ("a OR AND b", "syntax", 5, 8),
    ("{}", "syntax", 1, 2),
    ("{a b", "syntax", 4, 4),
    ("{a b)", "syntax", 4, 5),
    ("{a b}c", "syntax", 5, 6),
    ("{a AND b}", "syntax", 3, 6),
    ("a AROUND 0 b", "invalid_proximity", 9, 10),
    ("a AROUND 11 b", "invalid_proximity", 9, 11),
    ("a AROUND 03 b", "invalid_proximity", 9, 11),
    ("a AROUND 3 -b", "invalid_around", 0, 13),
    ("a AROUND 3 t:b", "invalid_around", 0, 14),
    ("-a AROUND 3 b", "invalid_around", 0, 13),
    ("(a b) AROUND 3 c", "invalid_around", 0, 16),
    ("a AROUND 3 b AROUND 3 c", "invalid_around", 0, 23),
    ("a AROUND 3 ", "invalid_around", 0, 10),
    ("a AROUND 3", "invalid_around", 0, 10),
    ("(a AROUND 3) b", "invalid_around", 1, 11),
    // reserved where a term starts, so the canonical text never reads differently
    ("AROUND 3 b", "invalid_around", 0, 8),
    ("a AND AROUND 3 b", "invalid_around", 6, 14),
    ("b (AROUND 3 x)", "invalid_around", 3, 11),
    ("{a AROUND 2 b}", "invalid_around", 3, 11),
    ("a OR AROUND 2 b", "invalid_around", 5, 13),
    ("x AROUND 2024 y", "invalid_proximity", 9, 13),
    // a trailing OR in braces
    ("{a OR } x", "syntax", 6, 7),
    ("{a | }", "syntax", 5, 6),
    ("a AROUND 3 OR b", "invalid_around", 0, 10),
    ("猫 newer_than:0d", "invalid_date", 4, 17),
    ("猫 newer_than:2h", "invalid_date", 4, 17),
    ("猫 newer_than:11y", "invalid_date", 4, 18),
    ("猫 older_than:d", "invalid_date", 4, 16),
    ("猫 older_than:2日", "invalid_date", 4, 19),
  ] {
    let error = parse(input).expect_err(input);
    assert_eq!(error.code, code, "{input:?}");
    assert_eq!(
      json!(error.span),
      json!({"start": start, "end": end}),
      "{input:?}"
    );
  }
}

#[test]
fn grammar_6_forms_are_canonical() {
  let id = "ab".repeat(32);
  for (input, canonical) in [
    ("nost*", "nost*"),
    ("Nost*", "nost*"),
    ("ＮＯＳＴＲ*", "nostr*"),
    ("nip50*", "nip50*"),
    ("t:Nos*", "t:Nos*"),
    ("tag:#nos*", "t:nos*"),
    ("t:日本語*", "t:日本語*"),
    ("a BEFORE b", "a BEFORE b"),
    ("a BEFORE 3 b", "a BEFORE 3 b"),
    ("a BEFORE 3", "a BEFORE \"3\""),
    ("a BEFORE 3 OR b", "a BEFORE \"3\" OR b"),
    ("a -AROUND 3 b", "a -AROUND 3 b"),
    (
      "(東京 OR 大阪) AROUND 3 タワー",
      "(東京 OR 大阪) AROUND 3 タワー",
    ),
    (
      "{東京 大阪} AROUND 3 タワー",
      "(東京 OR 大阪) AROUND 3 タワー",
    ),
    (
      "タワー AROUND 3 {東京 | 大阪}",
      "タワー AROUND 3 (東京 OR 大阪)",
    ),
    ("\"東京 駅\" AROUND 2 タワー", "\"東京 駅\" AROUND 2 タワー"),
    ("a AROUND 2 \"b c\"", "a AROUND 2 \"b c\""),
    ("a AROUND 2 b", "\"a b\"~2"),
    ("x -(a BEFORE b)", "x -(a BEFORE b)"),
    ("x a BEFORE b y", "x a BEFORE b y"),
    ("x OR a BEFORE b", "x OR a BEFORE b"),
    ("\"OR\" BEFORE \"-x\"", "\"OR\" BEFORE \"-x\""),
    (&format!("similar:{id}"), &format!("similar:{id}")),
    (
      &format!("猫 similar:{} sort:newest", id.to_uppercase()),
      &format!("猫 similar:{id} sort:newest"),
    ),
    // other words with a star stay words
    ("*", "*"),
    ("a*b", "a*b"),
    ("https://example.com/*", "https://example.com/*"),
    ("**", "**"),
    ("t:\"a b*\"", "t:\"a b*\""),
  ] {
    let parsed = parse(input).unwrap_or_else(|error| panic!("{input:?}: {error:?}"));
    assert_eq!(parsed.canonical(), canonical, "{input:?}");
    let reparsed = parse(canonical).unwrap();
    assert_eq!(reparsed.canonical(), canonical, "{input:?}");
  }
  let ast = |q: &str| json!(parse(q).unwrap().ast);
  assert_eq!(
    ast("nost*"),
    json!({"type": "predicate", "predicate": {"type": "prefix", "value": "nost"}})
  );
  assert_eq!(
    ast("t:Nos*"),
    json!({"type": "predicate", "predicate": {"type": "tag_prefix", "value": "Nos"}})
  );
  assert_eq!(
    ast("(東京 OR \"大 阪\") AROUND 3 タワー"),
    json!({"type": "predicate", "predicate": {"type": "proximity", "value": {
      "left": [{"type": "word", "value": "東京"}, {"type": "quote", "value": "大 阪"}],
      "right": [{"type": "word", "value": "タワー"}],
      "relation": {"type": "around", "value": 3}
    }}})
  );
  assert_eq!(
    ast("a BEFORE b")["predicate"]["value"]["relation"],
    json!({"type": "before", "value": null})
  );
  assert_eq!(
    ast("a -AROUND 4 b")["predicate"]["value"]["relation"],
    json!({"type": "not_near", "value": 4})
  );
  assert_eq!(
    ast(&format!("similar:{id}")),
    json!({"type": "predicate", "predicate": {"type": "similar", "value": id}})
  );
}

#[test]
fn grammar_6_forms_count_and_refuse() {
  let id = "ab".repeat(32);
  // each form counts like its canonical form: a group's parentheses and ORs, the relation
  for (input, operators) in [
    ("nost*", 1),
    ("t:nos*", 1),
    ("a BEFORE b", 1),
    ("a -AROUND 2 b", 1),
    ("(a OR b) AROUND 3 c", 3),
    ("{a b} AROUND 3 c", 3),
    ("c AROUND 3 {a b}", 3),
    ("x -(a BEFORE b)", 3),
    (&format!("similar:{id}") as &str, 1),
  ] {
    let mut query = input.to_owned();
    for kind in 0..8 - operators {
      query.push_str(&format!(" kind:{kind}"));
    }
    assert!(parse(&query).is_ok(), "{query:?}");
    query.push_str(" kind:9");
    assert_eq!(
      parse(&query).err().map(|error| error.code),
      Some("too_many_operators"),
      "{query:?}"
    );
  }
  for (input, code, start, end) in [
    ("ab*", "invalid_prefix", 0, 3),
    ("東京*", "invalid_prefix", 0, 7),
    ("a1*", "invalid_prefix", 0, 3),
    ("nost* relay*", "too_many_prefixes", 6, 12),
    ("nost* -relay*", "too_many_prefixes", 7, 13),
    ("t:ab*", "invalid_prefix", 0, 5),
    ("t:abc* t:def*", "too_many_prefixes", 7, 13),
    ("BEFORE x", "invalid_around", 0, 6),
    ("a BEFORE", "invalid_around", 0, 8),
    ("a BEFORE OR b", "invalid_around", 0, 8),
    ("nost* AROUND 2 b", "invalid_around", 0, 16),
    ("a BEFORE nost*", "invalid_around", 0, 14),
    ("(a b) BEFORE c", "invalid_around", 0, 14),
    ("a BEFORE b BEFORE c", "invalid_around", 0, 19),
    ("a BEFORE 0 b", "invalid_proximity", 9, 10),
    ("a -AROUND 11 b", "invalid_proximity", 10, 12),
    ("{a BEFORE b}", "invalid_around", 3, 9),
  ] {
    let error = parse(input).expect_err(input);
    assert_eq!(error.code, code, "{input:?}");
    assert_eq!(
      json!(error.span),
      json!({"start": start, "end": end}),
      "{input:?}"
    );
  }
  for input in [
    format!("a OR similar:{id}"),
    format!("-similar:{id}"),
    format!("similar:{id} similar:{id}"),
  ] {
    assert_eq!(
      parse(&input).err().map(|error| error.code),
      Some("invalid_similar_placement"),
      "{input:?}"
    );
  }
  assert_eq!(
    parse("similar:example.com").err().map(|error| error.code),
    Some("invalid_value")
  );
  // `BEFORE:` is the key synonym, `before` a word
  assert!(parse("BEFORE:2026-01-01 a").is_ok());
  assert_eq!(parse("a before b").unwrap().canonical(), "a before b");
}
