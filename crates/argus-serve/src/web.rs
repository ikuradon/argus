//! Embedded WebUI delivery (docs/history/s5-design.md §6 and §10.5–§10.6).
//!
//! The files come from `build.rs` (`web/dist`, or a one-page stub when the WebUI was not
//! built). Everything is pre-compressed at build time; nothing is compressed at run time.

use http_body_util::Full;
use hyper::{
  HeaderMap, Response, StatusCode,
  body::Bytes,
  header::{self, HeaderValue},
};
use url::Url;

pub(crate) struct Rep {
  pub bytes: &'static [u8],
  pub etag: &'static str,
}

pub(crate) struct Asset {
  pub path: &'static str,
  pub mime: &'static str,
  pub immutable: bool,
  pub identity: Rep,
  pub br: Option<Rep>,
  pub gz: Option<Rep>,
}

include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));

pub(crate) enum Served {
  Reply(Response<Full<Bytes>>),
  NotFound,
  NotAcceptable,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Coding {
  Br,
  Gzip,
  Identity,
}

/// `Accept-Encoding` selection: q values, `*`, several header lines, `identity;q=0`.
/// `None` means that no representation is acceptable (406).
#[cfg(test)]
fn choose(headers: &HeaderMap, asset: &Asset) -> Option<Coding> {
  choose_from(headers, asset.br.is_some(), asset.gz.is_some())
}

fn choose_from(headers: &HeaderMap, has_br: bool, has_gz: bool) -> Option<Coding> {
  let mut br = None;
  let mut gzip = None;
  let mut identity = None;
  let mut star = None;
  let mut present = false;
  for value in headers.get_all(header::ACCEPT_ENCODING) {
    present = true;
    let Ok(value) = value.to_str() else { continue };
    for item in value.split(',') {
      let mut parts = item.split(';');
      let name = parts.next().unwrap_or("").trim().to_ascii_lowercase();
      if name.is_empty() {
        continue;
      }
      let mut q = 1.0_f32;
      for parameter in parts {
        if let Some((key, number)) = parameter.split_once('=')
          && key.trim().eq_ignore_ascii_case("q")
        {
          q = number.trim().parse::<f32>().unwrap_or(0.0).clamp(0.0, 1.0);
        }
      }
      match name.as_str() {
        "br" => br = Some(q),
        "gzip" | "x-gzip" => gzip = Some(q),
        "identity" => identity = Some(q),
        "*" => star = Some(q),
        _ => {}
      }
    }
  }
  if !present {
    return Some(Coding::Identity);
  }
  let br_q = if has_br {
    br.or(star).unwrap_or(0.0)
  } else {
    0.0
  };
  let gz_q = if has_gz {
    gzip.or(star).unwrap_or(0.0)
  } else {
    0.0
  };
  // An unlisted identity stays acceptable but ranks below any compressed form.
  let id_q = identity.or(star).unwrap_or(0.001);
  let mut best: Option<(Coding, f32)> = None;
  for (coding, q) in [
    (Coding::Br, br_q),
    (Coding::Gzip, gz_q),
    (Coding::Identity, id_q),
  ] {
    if q > 0.0 && best.is_none_or(|(_, top)| q > top) {
      best = Some((coding, q));
    }
  }
  best.map(|(coding, _)| coding)
}

pub(crate) fn matches_etag(headers: &HeaderMap, etag: &str) -> bool {
  headers
    .get_all(header::IF_NONE_MATCH)
    .iter()
    .filter_map(|value| value.to_str().ok())
    .flat_map(|value| value.split(','))
    .map(str::trim)
    .any(|candidate| candidate == "*" || candidate.trim_start_matches("W/") == etag)
}

/// A DNS name for a public origin: at least two labels of `[a-z0-9-]` (1..=63, no leading or
/// trailing hyphen, not a bare `xn--`), lowercase, no trailing dot, no wildcard.
fn public_dns_name(host: &str) -> bool {
  let labels: Vec<&str> = host.split('.').collect();
  labels.len() >= 2
    && host.len() <= 253
    && labels.iter().all(|label| {
      (1..=63).contains(&label.len())
        && *label != "xn--"
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
          .bytes()
          .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
    // an all-numeric last label would read as an IPv4 address
    && !labels
      .last()
      .is_some_and(|last| last.bytes().all(|b| b.is_ascii_digit()))
}

/// Validates `[serve].public_origin` and returns the WebSocket origin that goes into CSP.
///
/// Only a single, canonical origin is accepted: `https://<dns-name>[:port]`, or for development
/// `http://localhost`, `http://127.x.y.z` or `http://[::1]` (optionally with a port). The text must
/// equal the parsed origin's own serialization, so a trailing slash, an upper-case host, an explicit
/// default port, wildcards, lists and CSP keywords (`'self'`, `data:`) are all rejected.
pub(crate) fn ws_origin(origin: &str) -> Result<String, String> {
  if origin.is_empty() || origin.chars().any(|c| c.is_control() || c.is_whitespace()) {
    return Err("public_origin must not contain whitespace or control characters".into());
  }
  let url = Url::parse(origin).map_err(|error| format!("public_origin: {error}"))?;
  let (ws, secure) = match url.scheme() {
    "https" => ("wss", true),
    "http" => ("ws", false),
    _ => return Err("public_origin scheme must be http or https".into()),
  };
  let canonical = url.origin().ascii_serialization();
  if canonical != origin {
    return Err(
      "public_origin must be exactly scheme://host[:port]: lowercase, no trailing slash, no default port"
        .into(),
    );
  }
  if url.port() == Some(0) {
    return Err("public_origin port must not be 0".into());
  }
  let allowed = match url.host() {
    Some(url::Host::Domain(name)) if secure => public_dns_name(name),
    Some(url::Host::Domain(name)) => name == "localhost",
    Some(url::Host::Ipv4(ip)) => !secure && ip.is_loopback(),
    Some(url::Host::Ipv6(ip)) => !secure && ip.is_loopback(),
    None => false,
  };
  if !allowed {
    return Err(
      "public_origin must be one https:// DNS name (http:// only for loopback development)".into(),
    );
  }
  let rest = canonical
    .split_once("://")
    .map(|(_, rest)| rest)
    .ok_or("public_origin has no host")?;
  Ok(format!("{ws}://{rest}"))
}

pub(crate) fn csp(public_origin: Option<&str>) -> Result<String, String> {
  let mut connect = String::from("'self'");
  let mut upgrade = false;
  if let Some(origin) = public_origin {
    connect.push(' ');
    connect.push_str(&ws_origin(origin)?);
    upgrade = origin.starts_with("https:");
  }
  // `img-src https:`: avatars, banners and image previews load from the authors' own image hosts
  // (the reader can turn them off). Nothing else is loaded from elsewhere.
  let mut policy = format!(
    "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data: https:; \
         font-src 'none'; connect-src {connect}; base-uri 'none'; form-action 'none'; \
         frame-ancestors 'none'; object-src 'none'; manifest-src 'none'; worker-src 'none'"
  );
  if upgrade {
    policy.push_str("; upgrade-insecure-requests");
  }
  Ok(policy)
}

/// Where `index.html` holds the link-preview tags that need the absolute public origin.
const OG_MARKER: &str = "<!--argus:og-->";

fn html_attribute(text: &str) -> String {
  text
    .replace('&', "&amp;")
    .replace('"', "&quot;")
    .replace('<', "&lt;")
    .replace('>', "&gt;")
}

/// The longest expression a card link carries (the grammar's byte limit).
const CARD_QUERY_BYTES: usize = 1024;
/// Characters of the expression shown in a card's title.
const CARD_TITLE_CHARS: usize = 80;

/// The expression of a card link (`/?q=…`, what the WebUI's share button copies), for the link
/// preview's title: decoded, at most 1,024 bytes, with control, format (bidi, zero-width) and
/// line-breaking characters turned into single spaces. `None` without a usable `q`.
/// Unicode general category Cf (format: bidi controls, zero-width, soft hyphen, tags, …) as of
/// Unicode 16, plus the line and paragraph separators: invisible in a preview, so not kept.
fn format_char(c: char) -> bool {
  matches!(
    c,
    '\u{ad}'
      | '\u{600}'..='\u{605}'
      | '\u{61c}'
      | '\u{6dd}'
      | '\u{70f}'
      | '\u{890}'..='\u{891}'
      | '\u{8e2}'
      | '\u{180e}'
      | '\u{200b}'..='\u{200f}'
      | '\u{2028}'..='\u{202e}'
      | '\u{2060}'..='\u{2064}'
      | '\u{2066}'..='\u{206f}'
      | '\u{feff}'
      | '\u{fff9}'..='\u{fffb}'
      | '\u{110bd}'
      | '\u{110cd}'
      | '\u{13430}'..='\u{1343f}'
      | '\u{1bca0}'..='\u{1bca3}'
      | '\u{1d173}'..='\u{1d17a}'
      | '\u{e0001}'
      | '\u{e0020}'..='\u{e007f}'
  )
}

fn card_query(query: Option<&str>) -> Option<String> {
  let (_, raw) = url::form_urlencoded::parse(query?.as_bytes()).find(|(key, _)| key == "q")?;
  if raw.len() > CARD_QUERY_BYTES {
    return None;
  }
  let cleaned: String = raw
    .chars()
    .map(|c| {
      if c.is_control() || c.is_whitespace() || format_char(c) {
        ' '
      } else {
        c
      }
    })
    .collect();
  let words: Vec<&str> = cleaned.split(' ').filter(|w| !w.is_empty()).collect();
  (!words.is_empty()).then(|| words.join(" "))
}

/// Replaces the `content` of the first `<meta {key} content="…"` in the page.
fn set_meta(page: &mut String, key: &str, value: &str) {
  let head = format!("<meta {key} content=\"");
  let Some(at) = page.find(&head) else { return };
  let start = at + head.len();
  let Some(len) = page[start..].find('"') else {
    return;
  };
  page.replace_range(start..start + len, &html_attribute(value));
}

/// `index.html` with `og:url` and `og:image` filled from the public origin (already validated by
/// `ws_origin`), and its ETag. `None` when the page has no marker (the stub). The page is small, so
/// this one representation is sent uncompressed: nothing is compressed at run time.
///
/// A card link (`/?q=…`) gets the expression as its title (page, `og:title`, description): never
/// any post, profile or result count, so a link preview shows only what the sharer wrote.
fn index_for_origin(html: &[u8], origin: &str, query: Option<&str>) -> Option<(Bytes, String)> {
  let text = std::str::from_utf8(html).ok()?;
  if !text.contains(OG_MARKER) {
    return None;
  }
  let card = card_query(query);
  let url = match &card {
    Some(q) => format!(
      "{origin}/?q={}",
      url::form_urlencoded::byte_serialize(q.as_bytes()).collect::<String>()
    ),
    None => format!("{origin}/"),
  };
  let origin = html_attribute(origin);
  let url = html_attribute(&url);
  let tags = format!(
    "<meta property=\"og:url\" content=\"{url}\" />\n    \
     <meta property=\"og:image\" content=\"{origin}/og.jpg\" />\n    \
     <meta property=\"og:image:width\" content=\"1200\" />\n    \
     <meta property=\"og:image:height\" content=\"630\" />"
  );
  let mut page = text.replacen(OG_MARKER, &tags, 1);
  if let Some(q) = card {
    let shown: String = if q.chars().count() > CARD_TITLE_CHARS {
      q.chars().take(CARD_TITLE_CHARS).chain(['…']).collect()
    } else {
      q
    };
    let title = format!("「{shown}」の検索 — Argus");
    let description =
      format!("Argus（Nostr の日本語全文検索）で「{shown}」を検索した結果を開きます。");
    set_meta(&mut page, "property=\"og:title\"", &title);
    set_meta(&mut page, "property=\"og:description\"", &description);
    set_meta(&mut page, "name=\"description\"", &description);
    if let (Some(open), Some(close)) = (page.find("<title>"), page.find("</title>"))
      && open < close
    {
      page.replace_range(open + "<title>".len()..close, &html_attribute(&title));
    }
  }
  let etag = etag_of(page.as_bytes(), "o");
  Some((Bytes::from(page), etag))
}

/// The OpenSearch description (browser search engine registration), for a public origin only:
/// its URLs must be absolute. The browser opens `/?q=…`, which the page turns into `#q=…` at once.
fn opensearch(origin: &str) -> Bytes {
  let origin = html_attribute(origin);
  Bytes::from(format!(
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
     <OpenSearchDescription xmlns=\"http://a9.com/-/spec/opensearch/1.1/\" \
     xmlns:moz=\"http://www.mozilla.org/2006/browser/search/\">\n  \
     <ShortName>Argus</ShortName>\n  \
     <Description>Nostr の投稿を日本語で全文検索</Description>\n  \
     <InputEncoding>UTF-8</InputEncoding>\n  \
     <Image width=\"180\" height=\"180\" type=\"image/png\">{origin}/apple-touch-icon.png</Image>\n  \
     <Url type=\"text/html\" method=\"get\" template=\"{origin}/?q={{searchTerms}}\"/>\n  \
     <Url type=\"application/opensearchdescription+xml\" rel=\"self\" template=\"{origin}/opensearch.xml\"/>\n  \
     <moz:SearchForm>{origin}/</moz:SearchForm>\n\
     </OpenSearchDescription>\n"
  ))
}

const OPENSEARCH_PATH: &str = "/opensearch.xml";
const OPENSEARCH_MIME: &str = "application/opensearchdescription+xml; charset=utf-8";

pub(crate) fn etag_of(body: &[u8], prefix: &str) -> String {
  use sha2::{Digest, Sha256};
  Sha256::digest(body)
    .iter()
    .take(8)
    .fold(format!("\"{prefix}"), |mut out, byte| {
      use std::fmt::Write as _;
      let _ = write!(out, "{byte:02x}");
      out
    })
    + "\""
}

pub(crate) fn serve(
  path: &str,
  query: Option<&str>,
  headers: &HeaderMap,
  public_origin: Option<&str>,
) -> Served {
  // a page has one address: its file name is not a second one
  let wanted = match path {
    "/" => "/index.html",
    "/stats" => "/stats.html",
    "/index.html" | "/stats.html" => return Served::NotFound,
    _ => path,
  };
  if path == OPENSEARCH_PATH {
    return match public_origin.filter(|origin| ws_origin(origin).is_ok()) {
      Some(origin) => {
        let body = opensearch(origin);
        let etag = etag_of(&body, "s");
        generated(headers, public_origin, body, &etag, OPENSEARCH_MIME)
      }
      None => Served::NotFound,
    };
  }
  let Some(asset) = ASSETS.iter().find(|asset| asset.path == wanted) else {
    return Served::NotFound;
  };
  let Ok(policy) = csp(public_origin) else {
    return Served::NotFound;
  };
  // The page with the absolute link-preview tags, when there is a public origin.
  let page = public_origin
    .filter(|_| wanted == "/index.html")
    .and_then(|origin| index_for_origin(asset.identity.bytes, origin, query));
  let compressed = page.is_none();
  let Some(coding) = choose_from(
    headers,
    compressed && asset.br.is_some(),
    compressed && asset.gz.is_some(),
  ) else {
    return Served::NotAcceptable;
  };
  let (etag, body, encoding): (&str, Bytes, Option<&'static str>) = match (&page, coding) {
    (Some((body, etag)), _) => (etag.as_str(), body.clone(), None),
    (None, Coding::Br) if asset.br.is_some() => {
      let rep = asset.br.as_ref().unwrap_or(&asset.identity);
      (rep.etag, Bytes::from_static(rep.bytes), Some("br"))
    }
    (None, Coding::Gzip) if asset.gz.is_some() => {
      let rep = asset.gz.as_ref().unwrap_or(&asset.identity);
      (rep.etag, Bytes::from_static(rep.bytes), Some("gzip"))
    }
    (None, _) => (
      asset.identity.etag,
      Bytes::from_static(asset.identity.bytes),
      None,
    ),
  };
  let vary = if path == "/" {
    "Accept, Accept-Encoding"
  } else {
    "Accept-Encoding"
  };
  let cache = if asset.immutable {
    "public, max-age=31536000, immutable"
  } else {
    "no-cache"
  };
  let mut builder = Response::builder()
    .header(header::CACHE_CONTROL, cache)
    .header(header::ETAG, etag)
    .header(header::VARY, vary)
    .header(header::CONTENT_SECURITY_POLICY, policy)
    .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
    .header(header::REFERRER_POLICY, "no-referrer")
    .header("cross-origin-opener-policy", "same-origin")
    // The link preview image is loaded by other sites' pages (Nostr web clients show it from here).
    .header(
      "cross-origin-resource-policy",
      if path == "/og.jpg" {
        "cross-origin"
      } else {
        "same-origin"
      },
    )
    .header(
      "permissions-policy",
      "camera=(), microphone=(), geolocation=(), interest-cohort=()",
    );
  let not_modified = matches_etag(headers, etag);
  if !not_modified {
    builder = builder.header(header::CONTENT_TYPE, asset.mime);
    if let Some(encoding) = encoding {
      builder = builder.header(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
    }
  }
  let (status, body) = if not_modified {
    (StatusCode::NOT_MODIFIED, Bytes::new())
  } else {
    (StatusCode::OK, body)
  };
  match builder.status(status).body(Full::new(body)) {
    Ok(reply) => Served::Reply(reply),
    Err(_) => Served::NotFound,
  }
}

/// A page made at run time (the OpenSearch description): sent uncompressed with the static headers.
fn generated(
  headers: &HeaderMap,
  public_origin: Option<&str>,
  body: Bytes,
  etag: &str,
  mime: &'static str,
) -> Served {
  let Ok(policy) = csp(public_origin) else {
    return Served::NotFound;
  };
  if choose_from(headers, false, false).is_none() {
    return Served::NotAcceptable;
  }
  let not_modified = matches_etag(headers, etag);
  let mut builder = Response::builder()
    .header(header::CACHE_CONTROL, "no-cache")
    .header(header::ETAG, etag)
    .header(header::VARY, "Accept-Encoding")
    .header(header::CONTENT_SECURITY_POLICY, policy)
    .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
    .header(header::REFERRER_POLICY, "no-referrer")
    .header("cross-origin-opener-policy", "same-origin")
    .header("cross-origin-resource-policy", "same-origin")
    .header(
      "permissions-policy",
      "camera=(), microphone=(), geolocation=(), interest-cohort=()",
    );
  if !not_modified {
    builder = builder.header(header::CONTENT_TYPE, mime);
  }
  let (status, body) = if not_modified {
    (StatusCode::NOT_MODIFIED, Bytes::new())
  } else {
    (StatusCode::OK, body)
  };
  match builder.status(status).body(Full::new(body)) {
    Ok(reply) => Served::Reply(reply),
    Err(_) => Served::NotFound,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn headers(values: &[(&'static str, &'static str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in values {
      map.append(
        header::HeaderName::from_static(name),
        HeaderValue::from_static(value),
      );
    }
    map
  }

  fn sample() -> Asset {
    Asset {
      path: "/x",
      mime: "text/plain",
      immutable: false,
      identity: Rep {
        bytes: b"x",
        etag: "\"a\"",
      },
      br: Some(Rep {
        bytes: b"b",
        etag: "\"b\"",
      }),
      gz: Some(Rep {
        bytes: b"g",
        etag: "\"g\"",
      }),
    }
  }

  #[test]
  fn accept_encoding_negotiation() {
    let asset = sample();
    let pick = |values: &[(&'static str, &'static str)]| choose(&headers(values), &asset);
    assert_eq!(pick(&[]), Some(Coding::Identity));
    assert_eq!(pick(&[("accept-encoding", "gzip, br")]), Some(Coding::Br));
    assert_eq!(
      pick(&[("accept-encoding", "br;q=0, gzip")]),
      Some(Coding::Gzip)
    );
    assert_eq!(
      pick(&[("accept-encoding", "gzip;q=0.5, br;q=0.8")]),
      Some(Coding::Br)
    );
    assert_eq!(
      pick(&[("accept-encoding", "identity")]),
      Some(Coding::Identity)
    );
    assert_eq!(pick(&[("accept-encoding", "*")]), Some(Coding::Br));
    assert_eq!(
      pick(&[("accept-encoding", "deflate")]),
      Some(Coding::Identity)
    );
    assert_eq!(pick(&[("accept-encoding", "identity;q=0")]), None);
    assert_eq!(
      pick(&[("accept-encoding", "br;q=0, gzip;q=0, identity;q=0")]),
      None
    );
    assert_eq!(pick(&[("accept-encoding", "*;q=0")]), None);
    assert_eq!(
      pick(&[("accept-encoding", "gzip;q=0"), ("accept-encoding", "br")]),
      Some(Coding::Br)
    );
    assert_eq!(
      pick(&[("accept-encoding", "br;q=bad, gzip")]),
      Some(Coding::Gzip)
    );
  }

  #[test]
  fn if_none_match_lists_and_weak_tags() {
    let h = headers(&[("if-none-match", "\"x\", W/\"a\"")]);
    assert!(matches_etag(&h, "\"a\""));
    assert!(!matches_etag(&h, "\"b\""));
    assert!(matches_etag(&headers(&[("if-none-match", "*")]), "\"b\""));
    assert!(!matches_etag(&headers(&[]), "\"b\""));
  }

  #[test]
  fn public_origin_is_validated_and_mapped_to_a_websocket_origin() {
    assert_eq!(
      ws_origin("https://search.example").unwrap(),
      "wss://search.example"
    );
    assert_eq!(
      ws_origin("http://127.0.0.1:8123").unwrap(),
      "ws://127.0.0.1:8123"
    );
    assert_eq!(
      ws_origin("https://search.example:8443").unwrap(),
      "wss://search.example:8443"
    );
    for bad in [
      "",
      "ftp://x.example",
      "https://user@x.example",
      "https://x.example/path",
      "https://x.example?q=1",
      "https://x.example#f",
      "https://x.example; script-src *",
      "https://x.example wss://evil.example",
      "x.example",
      "javascript:alert(1)",
    ] {
      assert!(ws_origin(bad).is_err(), "{bad}");
    }
  }

  #[test]
  fn public_origin_accepts_only_a_single_canonical_origin() {
    for good in [
      "https://search.example",
      "https://search.example:8443",
      "http://localhost:8123",
      "http://localhost",
      "http://127.0.0.1:8123",
      "http://[::1]:8123",
    ] {
      assert!(ws_origin(good).is_ok(), "{good}");
    }
    for bad in [
      "https://*",
      "https://*.example",
      "https://a.*",
      "https://a.example/",
      "https://A.example",
      "https://a.example:443",
      "https://a.example:0",
      "https://a.example:99999",
      "https://a_b.example",
      "https://a..example",
      "https://a.example.",
      "https://-a.example",
      "https://'self'",
      "https://data:",
      "https://localhost",
      "https://127.0.0.1",
      "https://[::1]",
      "http://search.example",
      "http://search.example:8080",
      "http://localhost.example",
      "http://10.0.0.5:8080",
      "https://xn--.example",
      "https://a.example\u{0}",
      "https://a.example,wss://b.example",
      "wss://a.example",
      "https://a.example:8443/",
    ] {
      assert!(ws_origin(bad).is_err(), "{bad}");
    }
  }

  #[test]
  fn index_gets_absolute_preview_tags_only_with_a_public_origin() {
    let html = b"<head>\n    <!--argus:og-->\n</head>";
    let (page, etag) = index_for_origin(html, "https://search.example", None).unwrap();
    let page = std::str::from_utf8(&page).unwrap();
    assert!(
      page.contains("<meta property=\"og:image\" content=\"https://search.example/og.jpg\" />")
    );
    assert!(page.contains("<meta property=\"og:url\" content=\"https://search.example/\" />"));
    assert!(!page.contains("argus:og"));
    assert!(etag.starts_with("\"o") && etag.ends_with('"') && etag.len() == 19);
    // another origin, another page and tag
    let (_, other) = index_for_origin(html, "https://other.example", None).unwrap();
    assert_ne!(etag, other);
    // attribute text is escaped even though ws_origin never lets such an origin through
    let (odd, _) = index_for_origin(html, "https://a.example\"><script>", None).unwrap();
    assert!(
      std::str::from_utf8(&odd)
        .unwrap()
        .contains("a.example&quot;&gt;&lt;script&gt;/og.jpg")
    );
    // no marker (the stub): nothing to fill
    assert!(index_for_origin(b"<p>stub</p>", "https://search.example", None).is_none());
  }

  #[test]
  fn card_links_carry_only_the_expression_into_the_preview() {
    let html = "<head>\n    <title>Argus — Nostr 検索</title>\n    \
                <meta name=\"description\" content=\"既定の説明\" />\n    \
                <meta property=\"og:title\" content=\"Argus — Nostr 検索\" />\n    \
                <meta property=\"og:description\" content=\"既定の説明\" />\n    \
                <!--argus:og-->\n</head>";
    let page = |query: Option<&str>| {
      let (bytes, etag) =
        index_for_origin(html.as_bytes(), "https://search.example", query).unwrap();
      (String::from_utf8(bytes.to_vec()).unwrap(), etag)
    };
    let (plain, plain_tag) = page(None);
    assert!(plain.contains("<title>Argus — Nostr 検索</title>"));
    assert!(plain.contains("content=\"https://search.example/\""));
    let (card, card_tag) = page(Some("q=%E7%8C%AB+%22a%22+%3Cb%3E%26&x=1"));
    assert_ne!(plain_tag, card_tag);
    let title = "「猫 &quot;a&quot; &lt;b&gt;&amp;」の検索 — Argus";
    assert!(card.contains(&format!("<title>{title}</title>")), "{card}");
    assert!(card.contains(&format!(
      "<meta property=\"og:title\" content=\"{title}\" />"
    )));
    assert!(
      card.contains("<meta name=\"description\" content=\"Argus（Nostr の日本語全文検索）で「猫")
    );
    assert!(!card.contains("既定の説明"));
    assert!(card.contains(
      "<meta property=\"og:url\" content=\"https://search.example/?q=%E7%8C%AB+%22a%22+%3Cb%3E%26\" />"
    ));
    // controls, bidi and zero-width characters become spaces; long expressions are cut
    assert_eq!(
      card_query(Some("q=a%0A%E2%80%AEb%E2%80%8B%20c")).as_deref(),
      Some("a b c")
    );
    // every format character (Arabic letter mark, soft hyphen, tag characters, …) as well
    assert_eq!(
      card_query(Some("q=a%D8%9Cb%C2%ADc%F3%A0%80%81d%EF%BF%B9e")).as_deref(),
      Some("a b c d e")
    );
    // the first q counts; an invalid percent sequence is kept as text, never a panic
    assert_eq!(card_query(Some("q=one&q=two")).as_deref(), Some("one"));
    assert_eq!(card_query(Some("q=%E7%8C&x")).as_deref(), Some("\u{fffd}"));
    assert_eq!(card_query(Some("q=%zz")).as_deref(), Some("%zz"));
    let (long, _) = page(Some(&format!("q={}", "%E7%8C%AB".repeat(100))));
    assert!(long.contains(&format!("「{}…」", "猫".repeat(80))));
    // no q, an empty or whitespace q, or one over the grammar's byte limit: the plain page
    for query in ["x=1", "q=", "q=%20%0A", &format!("q={}", "a".repeat(1025))] {
      assert_eq!(page(Some(query)).1, plain_tag, "{query}");
    }
    assert!(
      page(Some(&format!("q={}", "a".repeat(1024))))
        .0
        .contains("aaa…」")
    );
  }

  #[test]
  fn opensearch_description_needs_a_public_origin() {
    assert!(matches!(
      serve("/opensearch.xml", None, &headers(&[]), None),
      Served::NotFound
    ));
    let Served::Reply(reply) = serve(
      "/opensearch.xml",
      None,
      &headers(&[("accept-encoding", "br, gzip")]),
      Some("https://search.example"),
    ) else {
      panic!("no description");
    };
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
      reply.headers()[header::CONTENT_TYPE],
      "application/opensearchdescription+xml; charset=utf-8"
    );
    assert!(reply.headers().get(header::CONTENT_ENCODING).is_none());
    assert!(
      reply
        .headers()
        .contains_key(header::CONTENT_SECURITY_POLICY)
    );
    let etag = reply.headers()[header::ETAG].to_str().unwrap().to_owned();
    assert_eq!(etag, etag_of(&opensearch("https://search.example"), "s"));
    let body = String::from_utf8(opensearch("https://search.example").to_vec()).unwrap();
    assert!(body.contains("template=\"https://search.example/?q={searchTerms}\""));
    assert!(body.contains("<ShortName>Argus</ShortName>"));
    let mut again = HeaderMap::new();
    again.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
    let Served::Reply(cached) = serve(
      "/opensearch.xml",
      None,
      &again,
      Some("https://search.example"),
    ) else {
      panic!("no reply");
    };
    assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
    assert!(matches!(
      serve(
        "/opensearch.xml",
        None,
        &headers(&[("accept-encoding", "identity;q=0")]),
        Some("https://search.example")
      ),
      Served::NotAcceptable
    ));
  }

  #[test]
  fn csp_has_no_inline_or_external_sources() {
    let local = csp(None).unwrap();
    assert!(local.contains("connect-src 'self';"));
    // remote images over https only; scripts, styles, fonts and connections stay same-origin
    assert!(local.contains("img-src 'self' data: https:;"));
    assert!(!local.contains("http:") && !local.contains('*'));
    assert!(!local.contains("unsafe-"));
    assert!(!local.contains("upgrade-insecure-requests"));
    let public = csp(Some("https://search.example")).unwrap();
    assert!(public.contains("connect-src 'self' wss://search.example;"));
    assert!(public.ends_with("upgrade-insecure-requests"));
    let dev = csp(Some("http://127.0.0.1:9000")).unwrap();
    assert!(dev.contains("ws://127.0.0.1:9000"));
    assert!(csp(Some("https://a.example/x")).is_err());
  }
}
