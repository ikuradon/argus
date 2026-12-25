//! Model version strings (design §5.4): what produced a score, so a change re-scores.

use std::{io, path::Path};

use sha2::{Digest, Sha256};

use crate::laya::{CHECKPOINT_REVISION, Precision, QUESTIONS_REVISION};

fn sha8(path: &Path) -> io::Result<String> {
  let mut hasher = Sha256::new();
  io::copy(&mut std::fs::File::open(path)?, &mut hasher)?;
  Ok(hex::encode(hasher.finalize())[..8].to_owned())
}

/// `laya-<checkpoint rev 8>-<onnx sha 8>-<questions revision>-l<max_len>-<fp32|int8>`. The sha is
/// of the graph file (`model.onnx` or `model.int8.onnx`); its weights file is pinned with it in
/// the image.
pub fn laya(graph: &Path, max_len: usize, precision: Precision) -> io::Result<String> {
  Ok(format!(
    "laya-{}-{}-{QUESTIONS_REVISION}-l{max_len}-{}",
    &CHECKPOINT_REVISION[..8],
    sha8(graph)?,
    precision.as_str()
  ))
}

/// `ruri<size>-<onnx sha 8>-<fp32|int8>-t128-doc:<prefix hash 4>-clean:<rule id>`, and
/// `-vnni`/`-novnni` for int8 (its output depends on VNNI).
pub fn ruri(graph: &Path, size: &str, precision: Precision) -> io::Result<String> {
  let prefix = hex::encode(Sha256::digest(crate::ruri::DOCUMENT_PREFIX.as_bytes()));
  let mut version = format!(
    "ruri{size}-{}-{}-t{}-doc:{}-clean:{}",
    sha8(graph)?,
    precision.as_str(),
    crate::ruri::MAX_TOKENS,
    &prefix[..4],
    argus_os::clean::CLEAN_RULE,
  );
  if precision == Precision::Int8 {
    version.push_str(if vnni() { "-vnni" } else { "-novnni" });
  }
  Ok(version)
}

pub fn vnni() -> bool {
  #[cfg(target_arch = "x86_64")]
  {
    std::arch::is_x86_feature_detected!("avx512vnni")
      || std::arch::is_x86_feature_detected!("avxvnni")
  }
  #[cfg(not(target_arch = "x86_64"))]
  {
    false
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn versions_name_their_inputs_and_fit_the_record_limit() {
    let dir = tempfile::tempdir().unwrap();
    let graph = dir.path().join("model.onnx");
    std::fs::write(&graph, b"graph").unwrap();
    let laya = laya(&graph, 256, Precision::Fp32).unwrap();
    assert!(laya.starts_with("laya-ed6524f5-") && laya.ends_with("-q1-l256-fp32"));
    let ruri = ruri(&graph, "130m", Precision::Int8).unwrap();
    assert!(
      ruri.starts_with("ruri130m-")
        && ruri.contains("-int8-t128-doc:")
        && ruri.contains("-clean:r3-")
    );
    assert!(ruri.ends_with("vnni"));
    assert!(
      laya.len() <= argus_proto::score::MAX_VERSION_BYTES
        && ruri.len() <= argus_proto::score::MAX_VERSION_BYTES
    );
  }
}
