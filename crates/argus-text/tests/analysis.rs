use argus_text::{Media, contains_cjk, extract_features, normalize};

#[test]
fn normalize_folds_width_kana_and_variation_selectors() {
  for group in [
    ["ｶﾀｶﾅ", "カタカナ", "かたかな"],
    ["ＡＢＣ", "AbC", "abc"],
    ["りんご", "リンゴ", "ﾘﾝｺﾞ"],
  ] {
    assert_eq!(normalize(group[0]), normalize(group[1]));
    assert_eq!(normalize(group[1]), normalize(group[2]));
  }
  assert_eq!(normalize("ヶ"), "ゖ");
  assert_eq!(normalize("ヶ月"), "ゖ月");
  assert_ne!(normalize("ヶ月"), normalize("か月"));
  assert_eq!(normalize("⚡︎"), "⚡");
  assert_eq!(normalize("⚡️1️⃣"), "⚡1\u{20e3}");
  assert!(contains_cjk("𠮷 ㄅ 한 ｶ ー"));
  assert!(!contains_cjk("abc ⚡"));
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
