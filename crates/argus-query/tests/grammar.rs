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
  for n in [4, 5] {
    assert!(parse(&"kind:1 ".repeat(n)).is_ok());
  }
  assert_eq!(
    parse(&"kind:1 ".repeat(6)).unwrap_err().code,
    "too_many_operators"
  );
  assert_eq!(
    parse(&"domain:x ".repeat(6)).unwrap_err().code,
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
