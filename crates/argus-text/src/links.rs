use std::collections::BTreeSet;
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
  for url in urls(content) {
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

fn urls(text: &str) -> impl Iterator<Item = Url> + '_ {
  let mut rest = text;
  std::iter::from_fn(move || {
    loop {
      let (prefix, tail) = rest.split_once("://")?;
      let start = ["https", "http"].into_iter().find_map(|scheme| {
        let start = prefix.len().checked_sub(scheme.len())?;
        prefix
          .get(start..)?
          .eq_ignore_ascii_case(scheme)
          .then_some(start)
      });
      if let Some(start) = start
        && !prefix[..start]
          .chars()
          .next_back()
          .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
      {
        let end = tail.find(url_boundary).unwrap_or(tail.len());
        let part = &rest[start..prefix.len() + 3 + end];
        rest = &tail[end..];
        if let Some(url) = http_url(part.trim_end_matches(['.', ',', ';', '!', '?', ')', ']', '}']))
        {
          return Some(url);
        }
      } else {
        rest = tail;
      }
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

fn http_url(text: &str) -> Option<Url> {
  let (scheme, rest) = text.split_once("://")?;
  if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
    return None;
  }
  if rest.is_empty() {
    return None;
  }
  Url::parse(text).ok().filter(|url| url.has_host())
}

impl Features {
  fn include_url(&mut self, url: &Url) {
    self.media.insert(Media::Url);
    let ext = url
      .path()
      .rsplit('/')
      .next()
      .and_then(|name| name.rsplit_once('.'))
      .map(|(_, ext)| ext.to_ascii_lowercase());
    match ext.as_deref() {
      Some("avif" | "bmp" | "gif" | "heic" | "ico" | "jpeg" | "jpg" | "png" | "svg" | "webp") => {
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
