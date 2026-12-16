//! The load the mirror puts on the host, from the environment.

use std::ffi::OsString;

use anyhow::{Result, anyhow};

use crate::mirror::Tuning;

/// The default tuning with what `var` says. A variable that is unset or empty keeps the default;
/// one that is not a plain decimal integer of at least its minimum stops the start.
pub(crate) fn tuning(var: impl Fn(&str) -> Option<OsString>) -> Result<Tuning> {
  let number = |name: &str, default: u64, least: u64| -> Result<u64> {
    let Some(value) = var(name).filter(|value| !value.is_empty()) else {
      return Ok(default);
    };
    value
      .to_str()
      .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
      .and_then(|value| value.parse().ok())
      .filter(|&value| value >= least)
      .ok_or_else(|| anyhow!("{name} must be a decimal integer of at least {least}"))
  };
  let default = Tuning::default();
  let size = |name, default: usize, least| {
    number(name, default as u64, least).map(|value| usize::try_from(value).unwrap_or(usize::MAX))
  };
  Ok(Tuning {
    requests: size("ARGUS_MIRROR_BULK_CONCURRENCY", default.requests, 1)?,
    builders: size("ARGUS_MIRROR_BUILDERS", default.builders, 1)?,
    batch_bytes: size("ARGUS_MIRROR_BULK_BYTES", default.batch_bytes, 65_536)?,
    max_docs_per_sec: number("ARGUS_MIRROR_MAX_DOCS_PER_SEC", default.max_docs_per_sec, 0)?,
    ..default
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  fn read(name: &'static str, value: &'static str) -> Result<Tuning> {
    tuning(|asked| (asked == name).then(|| value.into()))
  }

  #[test]
  fn limits_come_from_the_environment_or_keep_their_defaults() {
    let default = tuning(|_| None).unwrap();
    assert_eq!(
      (
        default.requests,
        default.builders,
        default.batch_bytes,
        default.max_docs_per_sec
      ),
      (8, 4, 6_291_456, 0)
    );
    assert_eq!(
      read("ARGUS_MIRROR_BULK_CONCURRENCY", "").unwrap().requests,
      8
    );
    assert_eq!(
      read("ARGUS_MIRROR_BULK_CONCURRENCY", "1").unwrap().requests,
      1
    );
    assert_eq!(read("ARGUS_MIRROR_BUILDERS", "2").unwrap().builders, 2);
    assert_eq!(
      read("ARGUS_MIRROR_BULK_BYTES", "65536")
        .unwrap()
        .batch_bytes,
      65_536
    );
    assert_eq!(
      read("ARGUS_MIRROR_MAX_DOCS_PER_SEC", "500")
        .unwrap()
        .max_docs_per_sec,
      500
    );
    for (name, value) in [
      ("ARGUS_MIRROR_BULK_CONCURRENCY", "0"),
      ("ARGUS_MIRROR_BUILDERS", "-1"),
      ("ARGUS_MIRROR_BUILDERS", "+2"),
      ("ARGUS_MIRROR_BULK_BYTES", "65535"),
      ("ARGUS_MIRROR_BULK_BYTES", "6M"),
      ("ARGUS_MIRROR_MAX_DOCS_PER_SEC", " 5"),
      ("ARGUS_MIRROR_MAX_DOCS_PER_SEC", "99999999999999999999"),
    ] {
      let error = read(name, value).unwrap_err().to_string();
      assert!(error.contains(name), "{name}={value:?}: {error}");
    }
  }
}
