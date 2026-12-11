use std::{
  env, fs,
  path::{Path, PathBuf},
  process::Command,
};

use serde_json::Value;
use sha2::{Digest, Sha256};

const ASSETS: &str = include_str!("../../spike/build/assets.json");
const ARCHIVE_ENV: &str = "ARGUS_UNIDIC_ARCHIVE";

fn main() -> Result<(), Box<dyn std::error::Error>> {
  println!("cargo:rerun-if-changed=../../spike/build/assets.json");
  println!("cargo:rerun-if-env-changed={ARCHIVE_ENV}");
  let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
  let assets: Value = serde_json::from_str(ASSETS)?;
  let lindera = &assets["lindera"];
  let file = lindera["unidic"]["published_file"]
    .as_str()
    .ok_or("missing UniDic file pin")?;
  let hash = lindera["unidic"]["published_sha256"]
    .as_str()
    .ok_or("missing UniDic hash pin")?;
  let base = lindera["published_base"]
    .as_str()
    .ok_or("missing UniDic URL pin")?;
  let archive = match env::var_os(ARCHIVE_ENV) {
    Some(path) => {
      let path = PathBuf::from(path).canonicalize()?;
      println!("cargo:rerun-if-changed={}", path.display());
      verify_archive(&path, hash)?;
      path
    }
    None => download(&out, file, &format!("{base}{file}"), hash)?,
  };
  let status = Command::new("unzip")
    .args(["-q", "-o"])
    .arg(archive)
    .arg("-d")
    .arg(&out)
    .status()?;
  if !status.success() {
    return Err("cannot unpack pinned UniDic archive".into());
  }
  println!("cargo:rustc-env=LINDERA_WORK_DIR={}", out.display());
  Ok(())
}

fn verify_archive(path: &Path, hash: &str) -> Result<(), Box<dyn std::error::Error>> {
  let actual = hex::encode(Sha256::digest(fs::read(path)?));
  if actual != hash {
    return Err("UniDic ZIP hash mismatch; supply the pinned archive".into());
  }
  Ok(())
}

fn download(
  out: &Path,
  file: &str,
  url: &str,
  hash: &str,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
  let archive = out.join(file);
  if !archive.exists() {
    let temporary = out.join("unidic.zip.part");
    let status = Command::new("curl")
      .args([
        "--fail",
        "--location",
        "--silent",
        "--show-error",
        "--max-time",
        "240",
        "--output",
      ])
      .arg(&temporary)
      .arg(url)
      .status()?;
    if !status.success() {
      return Err("UniDic download failed; build offline with ARGUS_UNIDIC_ARCHIVE".into());
    }
    verify_archive(&temporary, hash)?;
    fs::rename(temporary, &archive)?;
  } else {
    verify_archive(&archive, hash)?;
  }
  Ok(archive)
}
