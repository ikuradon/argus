//! Embeds the prebuilt WebUI (`web/dist`) into the binary without needing Node.
//!
//! * `web/dist` absent and `ARGUS_REQUIRE_WEB` != 1 -> a one-page stub is embedded.
//! * `web/dist` absent and `ARGUS_REQUIRE_WEB=1`    -> the build fails.
//! * `web/dist` present                              -> it must validate, or the build fails
//!   (a broken dist is never silently replaced by the stub).
//!
//! `web/dist/manifest.tsv` lists the public files, 8 tab-separated fields: path, mime, then
//! sha256 and byte length of the identity, `.br` and `.gz` representations. All three files must
//! exist inside `dist` and match their own digest and length (the packer proved that br/gz
//! decode to the identity bytes). `index.html`, `stats.html` (the page `/stats`), `favicon.svg` and
//! `THIRD_PARTY.txt` are required, and what the two pages load from `/assets/` must be there;
//! `apple-touch-icon.png` and `og.jpg` are the only other files allowed outside `assets/`.

use std::{
  collections::BTreeMap,
  env,
  fmt::Write as _,
  fs,
  path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

const STUB_HTML: &str = "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Argus</title><p id=\"argus-web-stub\">argus-web-stub: the WebUI was not built into this binary.</p></html>\n";

fn main() {
  let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
  let dist = manifest_dir.join("../../web/dist");
  println!("cargo:rerun-if-env-changed=ARGUS_REQUIRE_WEB");
  println!("cargo:rerun-if-changed=build.rs");
  println!("cargo:rerun-if-changed=../../web/dist");
  let required = env::var("ARGUS_REQUIRE_WEB").is_ok_and(|value| value == "1");
  let built = dist.join("manifest.tsv").exists();
  if dist.exists() && !built {
    // `web/dist/.gitkeep` keeps the directory watched by cargo; anything else without a
    // manifest is a half-built output and must not silently fall back to the stub.
    let stray = fs::read_dir(&dist)
      .expect("read web/dist")
      .filter_map(Result::ok)
      .any(|item| item.file_name() != ".gitkeep");
    assert!(!stray, "invalid web/dist: files without manifest.tsv");
  }
  let code = if built {
    match load(&dist) {
      Ok(entries) => generate(&entries),
      Err(error) => panic!("invalid web/dist: {error}"),
    }
  } else if required {
    panic!("ARGUS_REQUIRE_WEB=1 but web/dist does not exist; run `just web-build`");
  } else {
    stub()
  };
  let out = PathBuf::from(env::var("OUT_DIR").expect("out dir")).join("web_assets.rs");
  fs::write(out, code).expect("write web_assets.rs");
}

struct Entry {
  path: String,
  mime: &'static str,
  files: [Option<(PathBuf, String)>; 3],
}

fn hex16(bytes: &[u8]) -> String {
  let digest = Sha256::digest(bytes);
  digest.iter().take(8).fold(String::new(), |mut out, byte| {
    let _ = write!(out, "{byte:02x}");
    out
  })
}

fn full_hex(bytes: &[u8]) -> String {
  Sha256::digest(bytes)
    .iter()
    .fold(String::new(), |mut out, byte| {
      let _ = write!(out, "{byte:02x}");
      out
    })
}

fn mime(path: &str) -> Option<&'static str> {
  match path.rsplit_once('.')?.1 {
    "html" => Some("text/html; charset=utf-8"),
    "js" => Some("text/javascript; charset=utf-8"),
    "css" => Some("text/css; charset=utf-8"),
    "svg" => Some("image/svg+xml"),
    "txt" => Some("text/plain; charset=utf-8"),
    "png" => Some("image/png"),
    "jpg" => Some("image/jpeg"),
    _ => None,
  }
}

fn allowed_path(path: &str) -> bool {
  if matches!(
    path,
    "index.html"
      | "stats.html"
      | "favicon.svg"
      | "apple-touch-icon.png"
      | "og.jpg"
      | "THIRD_PARTY.txt"
  ) {
    return true;
  }
  let Some(name) = path.strip_prefix("assets/") else {
    return false;
  };
  (name.ends_with(".js") || name.ends_with(".css"))
    && !name.is_empty()
    && !name.starts_with('.')
    && name
      .bytes()
      .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn walk(dir: &Path, found: &mut Vec<PathBuf>) -> Result<(), String> {
  for item in fs::read_dir(dir).map_err(|error| error.to_string())? {
    let path = item.map_err(|error| error.to_string())?.path();
    if path.is_dir() {
      walk(&path, found)?;
    } else {
      found.push(path);
    }
  }
  Ok(())
}

fn load(dist: &Path) -> Result<Vec<Entry>, String> {
  let root = dist
    .canonicalize()
    .map_err(|error| format!("dist: {error}"))?;
  let mut all = Vec::new();
  walk(&root, &mut all)?;
  if let Some(map) = all
    .iter()
    .find(|path| path.extension().is_some_and(|ext| ext == "map"))
  {
    return Err(format!("source map in dist: {}", map.display()));
  }
  let manifest = fs::read_to_string(root.join("manifest.tsv"))
    .map_err(|error| format!("manifest.tsv: {error}"))?;
  let mut seen = BTreeMap::new();
  for (number, line) in manifest.lines().enumerate() {
    let fields: Vec<&str> = line.split('\t').collect();
    // path, mime, then (sha256, bytes) for the identity, brotli and gzip representations
    let [
      path,
      declared_mime,
      digest,
      size,
      br_digest,
      br_size,
      gz_digest,
      gz_size,
    ] = fields[..]
    else {
      return Err(format!(
        "manifest.tsv line {}: expected 8 fields",
        number + 1
      ));
    };
    let declared = [(digest, size), (br_digest, br_size), (gz_digest, gz_size)];
    if !allowed_path(path) {
      return Err(format!("manifest path not allowed: {path}"));
    }
    let expected = mime(path).ok_or_else(|| format!("no mime for {path}"))?;
    if declared_mime != expected {
      return Err(format!("{path}: mime {declared_mime} != {expected}"));
    }
    if seen.contains_key(path) {
      return Err(format!("duplicate manifest path {path}"));
    }
    let mut files: [Option<(PathBuf, String)>; 3] = [None, None, None];
    for (slot, suffix) in ["", ".br", ".gz"].iter().enumerate() {
      let file = root.join(format!("{path}{suffix}"));
      let canonical = file
        .canonicalize()
        .map_err(|error| format!("{path}{suffix}: {error}"))?;
      if !canonical.starts_with(&root) || !canonical.is_file() {
        return Err(format!("{path}{suffix} escapes dist"));
      }
      let bytes = fs::read(&canonical).map_err(|error| error.to_string())?;
      if bytes.is_empty() {
        return Err(format!("{path}{suffix} is empty"));
      }
      // every representation is checked against its own digest and length
      let (want_digest, want_size) = declared[slot];
      if bytes.len().to_string() != want_size {
        return Err(format!("{path}{suffix}: length mismatch"));
      }
      if full_hex(&bytes) != want_digest {
        return Err(format!("{path}{suffix}: sha256 mismatch"));
      }
      println!("cargo:rerun-if-changed={}", canonical.display());
      files[slot] = Some((canonical, format!("\"{}\"", hex16(&bytes))));
    }
    seen.insert(path.to_string(), (expected, files));
  }
  for required in ["index.html", "stats.html", "favicon.svg", "THIRD_PARTY.txt"] {
    if !seen.contains_key(required) {
      return Err(format!("{required} is missing from manifest.tsv"));
    }
  }
  for page in ["index.html", "stats.html"] {
    let html = fs::read_to_string(root.join(page)).map_err(|error| error.to_string())?;
    let mut rest = html.as_str();
    while let Some(at) = rest.find("/assets/") {
      let tail = &rest[at + 1..];
      let end = tail
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-')))
        .unwrap_or(tail.len());
      let reference = &tail[..end];
      if !seen.contains_key(reference) {
        return Err(format!("{page} references missing {reference}"));
      }
      rest = &tail[end..];
    }
  }
  Ok(
    seen
      .into_iter()
      .map(|(path, (mime, files))| Entry { path, mime, files })
      .collect(),
  )
}

fn rep(file: &Option<(PathBuf, String)>) -> String {
  match file {
    Some((path, etag)) => format!(
      "Rep {{ bytes: include_bytes!({:?}), etag: {:?} }}",
      path.display().to_string(),
      etag
    ),
    None => unreachable!("validated"),
  }
}

fn generate(entries: &[Entry]) -> String {
  let mut out =
    String::from("pub(crate) const STUB: bool = false;\npub(crate) static ASSETS: &[Asset] = &[\n");
  for entry in entries {
    let immutable = entry.path.starts_with("assets/");
    let _ = writeln!(
      out,
      "    Asset {{ path: {:?}, mime: {:?}, immutable: {immutable}, identity: {}, br: Some({}), gz: Some({}) }},",
      format!("/{}", entry.path),
      entry.mime,
      rep(&entry.files[0]),
      rep(&entry.files[1]),
      rep(&entry.files[2]),
    );
  }
  out.push_str("];\n");
  out
}

fn stub() -> String {
  let etag = format!("\"{}\"", hex16(STUB_HTML.as_bytes()));
  format!(
    "pub(crate) const STUB: bool = true;\npub(crate) static ASSETS: &[Asset] = &[Asset {{ path: \"/index.html\", mime: \"text/html; charset=utf-8\", immutable: false, identity: Rep {{ bytes: {:?}.as_bytes(), etag: {:?} }}, br: None, gz: None }}];\n",
    STUB_HTML, etag
  )
}
