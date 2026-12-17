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

fn matches_etag(headers: &HeaderMap, etag: &str) -> bool {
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

/// `index.html` with `og:url` and `og:image` filled from the public origin (already validated by
/// `ws_origin`), and its ETag. `None` when the page has no marker (the stub). The page is small, so
/// this one representation is sent uncompressed: nothing is compressed at run time.
fn index_for_origin(html: &[u8], origin: &str) -> Option<(Bytes, String)> {
  use sha2::{Digest, Sha256};
  let text = std::str::from_utf8(html).ok()?;
  if !text.contains(OG_MARKER) {
    return None;
  }
  let origin = html_attribute(origin);
  let tags = format!(
    "<meta property=\"og:url\" content=\"{origin}/\" />\n    \
     <meta property=\"og:image\" content=\"{origin}/og.jpg\" />\n    \
     <meta property=\"og:image:width\" content=\"1200\" />\n    \
     <meta property=\"og:image:height\" content=\"630\" />"
  );
  let page = text.replacen(OG_MARKER, &tags, 1);
  let digest = Sha256::digest(page.as_bytes());
  let etag = digest
    .iter()
    .take(8)
    .fold(String::from("\"o"), |mut out, byte| {
      use std::fmt::Write as _;
      let _ = write!(out, "{byte:02x}");
      out
    })
    + "\"";
  Some((Bytes::from(page), etag))
}

pub(crate) fn serve(path: &str, headers: &HeaderMap, public_origin: Option<&str>) -> Served {
  let wanted = if path == "/" { "/index.html" } else { path };
  if path == "/index.html" {
    return Served::NotFound;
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
    .and_then(|origin| index_for_origin(asset.identity.bytes, origin));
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
    let (page, etag) = index_for_origin(html, "https://search.example").unwrap();
    let page = std::str::from_utf8(&page).unwrap();
    assert!(
      page.contains("<meta property=\"og:image\" content=\"https://search.example/og.jpg\" />")
    );
    assert!(page.contains("<meta property=\"og:url\" content=\"https://search.example/\" />"));
    assert!(!page.contains("argus:og"));
    assert!(etag.starts_with("\"o") && etag.ends_with('"') && etag.len() == 19);
    // another origin, another page and tag
    let (_, other) = index_for_origin(html, "https://other.example").unwrap();
    assert_ne!(etag, other);
    // attribute text is escaped even though ws_origin never lets such an origin through
    let (odd, _) = index_for_origin(html, "https://a.example\"><script>").unwrap();
    assert!(
      std::str::from_utf8(&odd)
        .unwrap()
        .contains("a.example&quot;&gt;&lt;script&gt;/og.jpg")
    );
    // no marker (the stub): nothing to fill
    assert!(index_for_origin(b"<p>stub</p>", "https://search.example").is_none());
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
