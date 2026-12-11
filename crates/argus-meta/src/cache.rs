//! The size of redb's page cache. redb defaults to 1 GiB per open database, allocated as the file
//! is read, which a 4 GB container cannot spare next to Tantivy (the schema 2 prototype was killed
//! by the kernel at 4.2 M deletions under a 1 GB limit for that reason). The cache is a fraction of
//! the memory this process may use: the cgroup limit when there is one, else the machine.

use std::{fs, path::PathBuf, sync::OnceLock};

const MIB: u64 = 1024 * 1024;
const MIN: u64 = 32 * MIB;
const MAX: u64 = 1024 * MIB;
/// One eighth: 128 MiB under a 1 GB limit, 512 MiB in a 4 GB container.
const SHARE: u64 = 8;

/// The cache size every open of the metadata file uses, decided once per process.
pub fn cache_bytes() -> usize {
  static BYTES: OnceLock<usize> = OnceLock::new();
  *BYTES.get_or_init(|| size_for(memory_limit()) as usize)
}

fn size_for(limit: Option<u64>) -> u64 {
  limit.map_or(MAX, |limit| (limit / SHARE).clamp(MIN, MAX))
}

/// The lowest memory limit of this process's cgroup and its ancestors (cgroup v2 `memory.max`, or
/// v1 `memory.limit_in_bytes`), else the machine's memory.
pub fn memory_limit() -> Option<u64> {
  cgroup_limit().or_else(machine_memory)
}

fn cgroup_limit() -> Option<u64> {
  let membership = fs::read_to_string("/proc/self/cgroup").ok()?;
  let mut limits = Vec::new();
  for line in membership.lines() {
    let mut fields = line.splitn(3, ':');
    let (Some(_), Some(controllers), Some(path)) = (fields.next(), fields.next(), fields.next())
    else {
      continue;
    };
    let (root, file) = if controllers.is_empty() {
      ("/sys/fs/cgroup", "memory.max")
    } else if controllers.split(',').any(|c| c == "memory") {
      ("/sys/fs/cgroup/memory", "memory.limit_in_bytes")
    } else {
      continue;
    };
    // Inside a cgroup namespace the path is `/`, and the limit is at the mount root.
    let mut dir = PathBuf::from(root).join(path.trim_start_matches('/'));
    loop {
      if let Some(limit) = fs::read_to_string(dir.join(file))
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        // v1 reports "no limit" as a huge number.
        .filter(|limit| *limit < 1 << 60)
      {
        limits.push(limit);
      }
      if dir.as_os_str() == root || !dir.pop() {
        break;
      }
    }
  }
  limits.into_iter().min()
}

fn machine_memory() -> Option<u64> {
  let info = fs::read_to_string("/proc/meminfo").ok()?;
  let line = info.lines().find(|line| line.starts_with("MemTotal:"))?;
  let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
  Some(kib * 1024)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_container_gets_a_fraction_of_its_limit_never_the_redb_default() {
    assert_eq!(size_for(Some(1_000_000_000)), 125_000_000);
    assert_eq!(size_for(Some(4 * 1024 * MIB)), 512 * MIB);
    assert_eq!(size_for(Some(64 * MIB)), MIN);
    assert_eq!(size_for(Some(64 * 1024 * MIB)), MAX);
    assert_eq!(size_for(None), MAX);
    let bytes = cache_bytes() as u64;
    assert!((MIN..=MAX).contains(&bytes));
  }
}
