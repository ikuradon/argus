use std::{collections::BTreeSet, ops::Range};
use url::{Host, Url};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Media {
  Image,
  Video,
  Url,
}

impl Media {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Image => "image",
      Self::Video => "video",
      Self::Url => "url",
    }
  }
}

#[derive(Default)]
pub struct Features {
  pub media: BTreeSet<Media>,
  pub sites: BTreeSet<String>,
}

pub fn extract_features(content: &str, tags: &[Vec<String>]) -> Features {
  let mut result = Features::default();
  for (_, url) in content_urls(content) {
    let Some(url) = url else { continue };
    result.include_url(&url);
    if let Some(host) = url.host() {
      result.include_host(host);
    }
  }

  for tag in tags {
    let [name, values @ ..] = tag.as_slice() else {
      continue;
    };
    if name != "imeta" {
      continue;
    }
    for value in values {
      if let Some(url) = value.strip_prefix("url ").and_then(http_url) {
        result.include_url(&url);
      } else if let Some(mime) = value.strip_prefix("m ") {
        let mime = mime.to_ascii_lowercase();
        if mime.starts_with("image/") {
          result.media.insert(Media::Image);
        }
        if mime.starts_with("video/") {
          result.media.insert(Media::Video);
        }
      }
    }
  }
  result
}

/// The http and https URLs written in `text`, in order: the bytes each takes up to the next
/// boundary (closing punctuation included, and also when it is not a valid URL), and the URL.
pub fn content_urls(text: &str) -> impl Iterator<Item = (Range<usize>, Option<Url>)> + '_ {
  let mut at = 0;
  std::iter::from_fn(move || {
    loop {
      let rest = &text[at..];
      let (prefix, tail) = rest.split_once("://")?;
      let start = ["https", "http"].into_iter().find_map(|scheme| {
        let start = prefix.len().checked_sub(scheme.len())?;
        prefix
          .get(start..)?
          .eq_ignore_ascii_case(scheme)
          .then_some(start)
      });
      let body = at + prefix.len() + 3;
      if let Some(start) = start
        && !prefix[..start]
          .chars()
          .next_back()
          .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
      {
        let start = at + start;
        let end = body + tail.find(url_boundary).unwrap_or(tail.len());
        at = end;
        let part = text[start..end].trim_end_matches(['.', ',', ';', '!', '?', ')', ']', '}']);
        return Some((start..end, http_url(part)));
      }
      at = body;
    }
  })
}

fn url_boundary(c: char) -> bool {
  c.is_whitespace()
    || matches!(
      c,
      '<' | '>' | '"' | '\'' | '`' | '「' | '」' | '『' | '』' | '。' | '、'
    )
}

/// An http or https URL with a host.
pub fn http_url(text: &str) -> Option<Url> {
  let (scheme, rest) = text.split_once("://")?;
  if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
    return None;
  }
  if rest.is_empty() {
    return None;
  }
  Url::parse(text).ok().filter(|url| url.has_host())
}

/// The file extension of a URL's path, in lower case.
pub fn extension(url: &Url) -> Option<String> {
  url
    .path()
    .rsplit('/')
    .next()
    .and_then(|name| name.rsplit_once('.'))
    .map(|(_, ext)| ext.to_ascii_lowercase())
}

/// Whether `ext` (lower case) is that of an image.
pub fn image_extension(ext: &str) -> bool {
  matches!(
    ext,
    "avif" | "bmp" | "gif" | "heic" | "ico" | "jpeg" | "jpg" | "png" | "svg" | "webp"
  )
}

impl Features {
  fn include_url(&mut self, url: &Url) {
    self.media.insert(Media::Url);
    let ext = extension(url);
    match ext.as_deref() {
      Some(ext) if image_extension(ext) => {
        self.media.insert(Media::Image);
      }
      Some("m3u8" | "m4v" | "mkv" | "mov" | "mp4" | "ogv" | "webm") => {
        self.media.insert(Media::Video);
      }
      _ => (),
    }
  }

  fn include_host(&mut self, host: Host<&str>) {
    let Host::Domain(domain) = host else {
      self.sites.insert(host.to_string());
      return;
    };
    let mut domain = domain.trim_end_matches('.');
    // a longer name does not exist, and OpenSearch would refuse the post for it
    if domain.len() > crate::keys::MAX_HOST_BYTES {
      return;
    }
    self.sites.insert(domain.into());
    while let Some((_, parent)) = domain
      .split_once('.')
      .filter(|(_, parent)| parent.contains('.'))
    {
      self.sites.insert(parent.into());
      domain = parent;
    }
  }
}
