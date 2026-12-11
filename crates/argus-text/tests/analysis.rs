use argus_text::{
  CjkQueryTokenizer, CjkTokenizer, JapaneseTokenizer, Media, StandardTokenizer, contains_cjk,
  extract_features, normalize,
};
use tantivy_tokenizer_api::{Token, TokenStream, Tokenizer};

fn tokens(mut tokenizer: impl Tokenizer, text: &str) -> Vec<Token> {
  let mut stream = tokenizer.token_stream(text);
  let mut result = Vec::new();
  stream.process(&mut |token| result.push(token.clone()));
  result
}

#[test]
fn standard_folds_width_kana_and_retains_each_symbol() {
  for group in [
    ["ｶﾀｶﾅ", "カタカナ", "かたかな"],
    ["ＡＢＣ", "AbC", "abc"],
    ["りんご", "リンゴ", "ﾘﾝｺﾞ"],
  ] {
    assert_eq!(normalize(group[0]), normalize(group[1]));
    assert_eq!(normalize(group[1]), normalize(group[2]));
  }
  let text = "ＡＢＣ ⚡🍣 ＼(＾▽＾)／";
  let tokens = tokens(StandardTokenizer, text);
  assert_eq!(
    tokens.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(),
    vec!["abc", "⚡", "🍣", "\\", "(", "^", "▽", "^", ")", "/"]
  );
  assert_eq!(&text[tokens[0].offset_from..tokens[0].offset_to], "ＡＢＣ");
  assert!(contains_cjk("𠮷 ㄅ 한 ｶ ー"));
  assert!(!contains_cjk("abc ⚡"));
}

#[test]
fn unidic_segments_normalized_japanese() {
  let tokenizer = JapaneseTokenizer::new().unwrap();
  let input = "ｶﾀｶﾅでリンゴを食べる。";
  let tokens = tokens(tokenizer, input);
  assert!(tokens.len() > 4);
  assert!(tokens.iter().any(|t| t.text == "りんご"));
  assert!(
    tokens
      .iter()
      .all(|t| input.get(t.offset_from..t.offset_to).is_some())
  );
}

#[test]
fn cjk_runs_emit_overlapping_bigrams_and_single_character_terms() {
  let index = tokens(CjkTokenizer, "雪が降る ⚡");
  let query = tokens(CjkQueryTokenizer, "雪が降");
  assert_eq!(
    query
      .iter()
      .map(|token| token.text.as_str())
      .collect::<Vec<_>>(),
    vec!["雪が", "が降"]
  );
  assert!(query.iter().all(|q| {
    index
      .iter()
      .any(|i| i.text == q.text && i.position == q.position)
  }));
  assert_eq!(tokens(CjkQueryTokenizer, "雪")[0].text, "雪");
  assert!(
    index
      .iter()
      .any(|token| token.text == "降" && token.position == 2)
  );
  assert!(!index.iter().any(|token| token.text.contains(' ')));
}

#[test]
fn extracts_body_domains_and_imeta_media() {
  let tags = vec![vec![
    "imeta".into(),
    "url https://cdn.invalid/media".into(),
    "m video/mp4".into(),
  ]];
  let features = extract_features(
    "See (HTTPS://img.Sub.Example.org/p.JPG?size=1), okay",
    &tags,
  );
  assert_eq!(
    features.media.into_iter().collect::<Vec<_>>(),
    vec![Media::Image, Media::Video, Media::Url]
  );
  assert_eq!(
    features.sites.into_iter().collect::<Vec<_>>(),
    vec!["example.org", "img.sub.example.org", "sub.example.org"]
  );
}

#[test]
fn finds_markdown_and_links_adjacent_to_japanese_text() {
  let features = extract_features(
    "[映像](https://video.example.invalid/v.mp4) 見てhttps://image.example.invalid/p.png。xhttps://ignored.invalid",
    &[],
  );
  assert_eq!(
    features.media.into_iter().collect::<Vec<_>>(),
    vec![Media::Image, Media::Video, Media::Url]
  );
  assert_eq!(
    features.sites.into_iter().collect::<Vec<_>>(),
    vec![
      "example.invalid",
      "image.example.invalid",
      "video.example.invalid"
    ]
  );
}

#[test]
fn standard_splits_latin_and_cjk_and_keeps_whole_emoji() {
  let input = "Rustを勉強 iPhone１２を買う 🇯🇵🇺🇸 👍🏽 👨‍👩‍👧 ⚡️1️⃣";
  let tokens = tokens(StandardTokenizer, input);
  assert_eq!(
    tokens
      .iter()
      .map(|token| token.text.as_str())
      .collect::<Vec<_>>(),
    [
      "rust",
      "を勉強",
      "iphone12",
      "を買う",
      "🇯🇵",
      "🇺🇸",
      "👍🏽",
      "👨‍👩‍👧",
      "⚡",
      "1\u{20e3}",
    ]
  );
  for token in &tokens[4..] {
    assert_eq!(
      normalize(&input[token.offset_from..token.offset_to]),
      token.text
    );
  }
  assert_eq!(&input[tokens[8].offset_from..tokens[8].offset_to], "⚡️");
  assert_eq!(normalize("⚡︎"), "⚡");
}

#[test]
fn small_kana_and_the_final_character_of_a_cjk_run_are_searchable() {
  assert_eq!(normalize("ヶ"), "ゖ");
  assert_eq!(normalize("ヶ月"), "ゖ月");
  assert_ne!(normalize("ヶ月"), normalize("か月"));
  let index = tokens(CjkTokenizer, "雪が降る！");
  let query = tokens(CjkQueryTokenizer, "る");
  assert_eq!(query[0].text, "る");
  assert!(
    index
      .iter()
      .any(|token| token.text == query[0].text && token.position == 3)
  );
}
